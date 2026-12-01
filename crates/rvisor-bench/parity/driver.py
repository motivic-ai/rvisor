"""Open-loop multi-process fleet driver for comparable data-primitive workloads.

Runs one OS process per client against `memory-shared`, `modal`, or `rvisor`,
schedules operations on an open-loop arrival grid (`t0 + phase + k / rate`)
without shifting late sends, coordinates workload phases over pipes (no sleeps),
optionally kills one client with `SIGKILL` mid-run, checks the collected crash-safe
JSONL histories with `data_workloads.checker`, and prints one `RESULT` line.
"""

from __future__ import annotations

import argparse
from collections import deque
import json
import math
import os
from pathlib import Path
import secrets
import select
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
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
                    return None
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
    """Compute open-loop lateness and intended-time latency directly from JSONL histories."""
    from data_workloads.history import OUTCOME_OK, iter_history_file

    lateness_ns: list[int] = []
    intended_latencies_ns: list[int] = []
    pending_intended: dict[tuple[str, str, int], int] = {}
    scheduled_ops = 0

    for path in history_paths:
        if not path.exists():
            continue
        for rec in iter_history_file(path):
            rtype = rec.get("type")
            if rtype == "start":
                intended = rec.get("intended_ns")
                if intended is not None:
                    intended_val = int(intended)
                    start_val = int(rec["start_ns"])
                    lateness_ns.append(max(0, start_val - intended_val))
                    op_id = (str(rec["workload"]), str(rec["client"]), int(rec["seq"]))
                    pending_intended[op_id] = intended_val
                    scheduled_ops += 1
            elif rtype == "end":
                op_id = (str(rec["workload"]), str(rec["client"]), int(rec["seq"]))
                intended_val = pending_intended.pop(op_id, None)
                if intended_val is not None and rec.get("outcome") == OUTCOME_OK:
                    end_val = int(rec["end_ns"])
                    intended_latencies_ns.append(max(0, end_val - intended_val))

    return {
        "scheduled_ops": scheduled_ops,
        "lateness_ms": _summarize_ns(lateness_ns),
        "intended_latency_ms": _summarize_ns(intended_latencies_ns),
    }


def _client_roles(workload: str, num_clients: int) -> list[tuple[str, str]]:
    """Return `(role, client_id)` for each client index `0 .. num_clients - 1`."""
    if workload == "dict_rw":
        return [("dict", f"dict-c{i}") for i in range(num_clients)]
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
        )
    raise ValueError(f"unknown adapter {adapter_name!r}")


def _emit_ctrl(line: str) -> None:
    sys.stdout.write(line + "\n")
    sys.stdout.flush()


def _run_worker(config_path: str) -> int:
    cfg = json.loads(Path(config_path).read_text(encoding="utf-8"))
    workloads_dir = Path(cfg["workloads_dir"])
    rvisor_sdk_dir = Path(cfg["rvisor_sdk_dir"]) if cfg.get("rvisor_sdk_dir") else None
    _configure_sys_path(workloads_dir, rvisor_sdk_dir if cfg["adapter"] == "rvisor" else None)

    from data_workloads.history import HistoryRecorder
    from data_workloads.workloads import (
        DictRwClient,
        QueueConsumerClient,
        QueueProducerClient,
        QueueRevisionsConsumerClient,
        QueueRevisionsProducerClient,
        WORKLOAD_DICT_RW,
        WORKLOAD_QUEUE_MPMC,
        WORKLOAD_QUEUE_REVISIONS,
        WorkloadConfig,
        validate_capabilities,
    )

    workload = str(cfg["workload"])
    role = str(cfg["role"])
    client_id = str(cfg["client_id"])
    client_index = int(cfg["client_index"])
    num_clients = int(cfg["num_clients"])
    rate = float(cfg["rate"])
    duration_s = float(cfg["duration"])

    wl_config = WorkloadConfig(
        name_prefix=str(cfg["name_prefix"]),
        num_clients=num_clients,
        ops_per_client=None,
        duration_s=duration_s,
        payload_bytes=int(cfg["payload_bytes"]),
        seed=int(cfg["seed"]),
        drain_timeout_s=float(cfg["drain_timeout"]),
        queue_visibility_timeout_s=float(cfg.get("queue_visibility_timeout", 0.0)),
    )

    stdin_reader = _LinePipeReader(sys.stdin.fileno())
    adapter = None
    recorder = None
    try:
        adapter = _build_worker_adapter(cfg)
        validate_capabilities(adapter, workload)

        recorder = HistoryRecorder(
            cfg["history_path"],
            workload=workload,
            adapter=adapter.name,
            labels=adapter.labels(),
            mark_file=cfg.get("mark_file"),
        )

        client: Any
        if workload == WORKLOAD_DICT_RW:
            client = DictRwClient(adapter, wl_config, client_id, client_index)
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

        start_line = stdin_reader.wait_line()
        if not start_line or not start_line.startswith("START "):
            return EXIT_INCOMPLETE
        t0_ns = int(start_line.split(" ", 1)[1].strip())
        phase = _phase_ns(client_index, num_clients, rate)

        if workload == WORKLOAD_DICT_RW:
            sched = OpenLoopSchedule(t0_ns, rate, phase_ns=phase, duration_s=duration_s)
            sched.run(lambda intended: client.step(recorder, intended_ns=intended))
            _emit_ctrl("PHASE1_DONE")
            cmd = stdin_reader.wait_line()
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

            sched.run(_prod_step)
            _emit_ctrl("PHASE1_DONE")
            _emit_ctrl("DONE")
            return EXIT_CLEAN

        # Consumer: open-loop step until parent signals DRAIN over stdin pipe.
        drain_cmd: list[str] = []

        def _check_ctrl() -> bool:
            if drain_cmd:
                return True
            line = stdin_reader.wait_line(timeout=0.0)
            if line is not None:
                drain_cmd.append(line)
                return True
            return False

        def _ctrl_sleep(secs: float) -> None:
            if drain_cmd:
                return
            line = stdin_reader.wait_line(timeout=secs)
            if line is not None:
                drain_cmd.append(line)

        sched = OpenLoopSchedule(t0_ns, rate, phase_ns=phase, duration_s=None)
        sched.run(
            lambda intended: client.step(recorder, timeout=0.0, intended_ns=intended),
            sleep_fn=_ctrl_sleep,
            should_stop=_check_ctrl,
        )
        cmd = drain_cmd[0] if drain_cmd else (stdin_reader.wait_line() or "")
        if cmd != "DRAIN":
            return EXIT_INCOMPLETE
        try:
            client.drain(recorder)
        except TimeoutError as exc:
            _emit_ctrl(f"DRAIN_TIMEOUT {exc}")
            return EXIT_INCOMPLETE
        _emit_ctrl("DONE")
        return EXIT_CLEAN
    finally:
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
    if args.clients < 1:
        return "--clients must be >= 1"
    if args.workload in ("queue_mpmc", "queue_revisions") and args.clients < 2:
        return f"{args.workload} requires --clients >= 2 (at least one producer and one consumer)"
    if not math.isfinite(args.rate) or args.rate <= 0.0:
        return "--rate must be finite and > 0"
    if not math.isfinite(args.duration) or args.duration <= 0.0:
        return "--duration must be finite and > 0"
    if not math.isfinite(args.drain_timeout) or args.drain_timeout <= 0.0:
        return "--drain-timeout must be finite and > 0"
    if args.payload_bytes < 8:
        return "--payload-bytes must be >= 8"
    if args.kill_client is not None:
        if args.kill_client < 0 or args.kill_client >= args.clients:
            return f"--kill-client must be in 0..{args.clients - 1}, got {args.kill_client}"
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
    if args.adapter == "rvisor" and not _parse_urls(args.urls):
        return "--adapter rvisor requires --urls or RVISOR_DATA_URL"
    workloads_dir = Path(args.workloads_dir)
    if not (workloads_dir / "data_workloads").is_dir():
        return f"--workloads-dir does not contain data_workloads/: {workloads_dir}"
    return None


def _preopen_modal_owner(
    namespace: str,
    workload: str,
    name_prefix: str,
    environment_name: str | None,
) -> Any:
    from modal_adapter import ModalAdapter

    owner = ModalAdapter(namespace, owner=True, environment_name=environment_name)
    try:
        if workload == "dict_rw":
            owner.open_dict(f"{name_prefix}:dict_rw")
        elif workload == "queue_mpmc":
            owner.open_queue(f"{name_prefix}:queue_mpmc")
        elif workload == "queue_revisions":
            owner.open_queue(f"fnq:{name_prefix}@1")
            owner.open_queue(f"fnq:{name_prefix}@2")
    except Exception:
        try:
            owner.close()
        except Exception:
            pass
        raise
    return owner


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
    lateness: Mapping[str, Any],
    intended_latency: Mapping[str, Any],
) -> str:
    labels = info.get("labels") or {}
    outcomes = info.get("outcomes") or {}
    parts = [
        "RESULT",
        f"workload={workload}",
        *(f"{k}={v}" for k, v in sorted(labels.items())),
        f"clients={clients}",
        f"duration_s={duration_s:.4f}",
        f"intended_rate={intended_rate:.2f}",
        f"achieved_rate={achieved_rate:.2f}",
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
    return " ".join(parts)


def run_driver(args: argparse.Namespace) -> int:
    err = _validate_args(args)
    if err is not None:
        print(f"error: {err}", file=sys.stderr)
        return EXIT_BAD_HISTORY

    workloads_dir = Path(args.workloads_dir).resolve()
    rvisor_sdk_dir = Path(args.rvisor_sdk_dir).resolve() if args.rvisor_sdk_dir else _DEFAULT_RVISOR_SDK_DIR
    _configure_sys_path(workloads_dir, rvisor_sdk_dir if args.adapter == "rvisor" else None)

    from data_workloads.checker import check_history_files
    from data_workloads.history import BadHistoryError

    namespace = args.namespace or f"rvp-{secrets.token_hex(4)}"
    name_prefix = "parity"
    kill_client: int | None = args.kill_client
    kill_after_s: float | None = (
        None
        if kill_client is None
        else (float(args.kill_after) if args.kill_after is not None else float(args.duration) * 0.5)
    )

    scratch_dir = Path(tempfile.mkdtemp(prefix="rvp-"))
    auto_out_dir: Path | None = None
    if args.out is not None:
        out_dir = Path(args.out)
        out_dir.mkdir(parents=True, exist_ok=True)
    else:
        auto_out_dir = Path(tempfile.mkdtemp(prefix="rvp-out-"))
        out_dir = auto_out_dir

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

        socket_path: str | None = None
        if args.adapter == "memory-shared":
            from shared_memory_adapter import SharedMemoryServer

            sock_p = scratch_dir / "s.sock"
            server = SharedMemoryServer(sock_p, fault=args.shared_fault)
            server.start()
            socket_path = str(sock_p)
        elif args.adapter == "modal":
            owner_adapter = _preopen_modal_owner(
                namespace, args.workload, name_prefix, args.modal_environment
            )

        roles = _client_roles(args.workload, args.clients)
        mark_file = scratch_dir / "kill.mark"
        history_paths: list[Path] = []
        urls = _parse_urls(args.urls) if args.adapter == "rvisor" else []
        driver_script = str(Path(__file__).resolve())
        env = dict(os.environ)
        env["PYTHONDONTWRITEBYTECODE"] = "1"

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
                "num_clients": args.clients,
                "rate": float(args.rate),
                "duration": float(args.duration),
                "seed": int(args.seed),
                "drain_timeout": float(args.drain_timeout),
                "payload_bytes": int(args.payload_bytes),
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
            while len(ready_set) < args.clients:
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

            t0_ns = time.monotonic_ns() + _START_LEAD_NS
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
                        procs[kill_client].wait(timeout=2.0)
                        killed_set.add(kill_client)
                        if readers[kill_client].fd in sel.get_map():
                            sel.unregister(readers[kill_client].fd)

                if not phase2_sent:
                    if args.workload == "dict_rw":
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

                timeout_s = 0.05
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
                        # Process exited 0 without DONE yet; drain remaining pipe lines until EOF.
                        while not readers[idx].eof:
                            for line in readers[idx].read_ready():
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
            rc = proc.wait(timeout=2.0)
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

        summary["driver"] = {
            "clients": args.clients,
            "rate_per_client": float(args.rate),
            "duration_s": float(args.duration),
            "phase1_elapsed_s": round(elapsed_phase1_s, 4),
            "intended_rate": round(intended_rate, 4),
            "achieved_rate": round(achieved_rate, 4),
            "killed_client": kill_client if kill_client in killed_set else None,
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
                lateness=sched_stats["lateness_ms"],
                intended_latency=sched_stats["intended_latency_ms"],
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
                owner_adapter.close()
            except Exception as exc:
                print(f"warning: owner adapter cleanup failed: {exc}", file=sys.stderr)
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
        choices=("dict_rw", "queue_mpmc", "queue_revisions"),
        default="dict_rw",
        help="Comparable workload to execute.",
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
    return run_driver(args)


if __name__ == "__main__":
    raise SystemExit(main())
