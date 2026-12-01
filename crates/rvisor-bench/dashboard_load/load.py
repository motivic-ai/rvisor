#!/usr/bin/env python3
"""Synthetic dashboard read-path load harness for rvisor /v1/frontend/* routes."""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from datetime import datetime, timezone
import http.client
import json
import math
from pathlib import Path
import platform
import queue
import random
import signal
import socket
import ssl
import sys
import threading
import time
from typing import Any, Callable, Mapping
import urllib.parse


def _import_rvisor() -> tuple[Any, Any, Any, Any]:
    try:
        from rvisor.client import Client, resolve_api_key, resolve_api_url
        from rvisor.errors import ApiError
        return Client, resolve_api_url, resolve_api_key, ApiError
    except ModuleNotFoundError:
        sdk_src = Path(__file__).resolve().parents[3] / "python" / "src"
        if sdk_src.is_dir() and str(sdk_src) not in sys.path:
            sys.path.insert(0, str(sdk_src))
        from rvisor.client import Client, resolve_api_key, resolve_api_url
        from rvisor.errors import ApiError
        return Client, resolve_api_url, resolve_api_key, ApiError


class _CountingReader:
    def __init__(self, fp: Any) -> None:
        self._fp = fp
        self.bytes_read = 0

    def readline(self, size: int | None = -1) -> bytes:
        data = self._fp.readline() if size is None else self._fp.readline(size)
        self.bytes_read += len(data)
        return data

    def read(self, size: int | None = -1) -> bytes:
        data = self._fp.read() if size is None else self._fp.read(size)
        self.bytes_read += len(data)
        return data

    def read1(self, size: int = -1) -> bytes:
        data = self._fp.read1(size)
        self.bytes_read += len(data)
        return data

    def readinto(self, buf: Any) -> int:
        n = self._fp.readinto(buf)
        if n:
            self.bytes_read += n
        return n

    def readinto1(self, buf: Any) -> int:
        n = self._fp.readinto1(buf)
        if n:
            self.bytes_read += n
        return n

    def __getattr__(self, name: str) -> Any:
        return getattr(self._fp, name)


class _CountingHTTPResponse(http.client.HTTPResponse):
    def __init__(self, sock: Any, *args: Any, **kwargs: Any) -> None:
        super().__init__(sock, *args, **kwargs)
        self._counter = _CountingReader(self.fp)
        self.fp = self._counter

    @property
    def wire_bytes(self) -> int:
        return self._counter.bytes_read


class _CountingHTTPConnection(http.client.HTTPConnection):
    response_class = _CountingHTTPResponse

    def connect(self) -> None:
        super().connect()
        if self.sock is not None:
            try:
                self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass


class _CountingHTTPSConnection(http.client.HTTPSConnection):
    response_class = _CountingHTTPResponse

    def connect(self) -> None:
        super().connect()
        if self.sock is not None:
            try:
                self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass


class _ViewerClient:
    """Single keep-alive HTTP/1.1 connection per viewer with exact wire-byte counting."""

    def __init__(self, base_url: str, api_key: str | None, timeout: float) -> None:
        parsed = urllib.parse.urlsplit(base_url.strip())
        scheme = parsed.scheme.lower()
        if scheme not in ("http", "https") or not parsed.hostname:
            raise ValueError(f"unsupported HTTP API URL: {base_url!r}")
        self._scheme = scheme
        self._host = parsed.hostname
        self._port = parsed.port or (443 if scheme == "https" else 80)
        self._base_path = parsed.path.rstrip("/")
        self._timeout = timeout
        self._headers: dict[str, str] = {
            "Accept": "application/json",
            "Connection": "keep-alive",
        }
        if api_key:
            self._headers["Authorization"] = f"Bearer {api_key}"
        self._conn: http.client.HTTPConnection | None = None

    def _ensure_conn(self) -> http.client.HTTPConnection:
        if self._conn is None:
            if self._scheme == "https":
                self._conn = _CountingHTTPSConnection(
                    self._host,
                    self._port,
                    timeout=self._timeout,
                    context=ssl.create_default_context(),
                )
            else:
                self._conn = _CountingHTTPConnection(
                    self._host, self._port, timeout=self._timeout
                )
        return self._conn

    def close(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            except Exception:
                pass
            self._conn = None

    def get(self, path: str) -> tuple[int, bytes, int, float, float, str | None]:
        full_path = f"{self._base_path}{path}"
        last_err: str | None = None
        for attempt in range(2):
            conn = self._ensure_conn()
            reused = conn.sock is not None
            send_s = time.monotonic()
            try:
                conn.request("GET", full_path, headers=self._headers)
                resp = conn.getresponse()
                body = resp.read()
                done_s = time.monotonic()
                wire_bytes = getattr(resp, "wire_bytes", len(body))
                if resp.will_close:
                    self.close()
                return resp.status, body, wire_bytes, send_s, done_s, None
            except (
                http.client.RemoteDisconnected,
                http.client.CannotSendRequest,
                http.client.ResponseNotReady,
                ConnectionResetError,
                BrokenPipeError,
                ConnectionAbortedError,
            ) as exc:
                self.close()
                last_err = f"{type(exc).__name__}: {exc}"
                if reused and attempt == 0:
                    continue
                return 0, b"", 0, send_s, time.monotonic(), last_err
            except Exception as exc:
                self.close()
                return 0, b"", 0, send_s, time.monotonic(), f"{type(exc).__name__}: {exc}"
        return 0, b"", 0, time.monotonic(), time.monotonic(), last_err


class _JsonlWriter:
    def __init__(self, path: str | Path) -> None:
        self._lock = threading.Lock()
        self._fh = open(path, "w", encoding="utf-8")

    def write(self, record: Mapping[str, Any]) -> None:
        line = json.dumps(record, separators=(",", ":")) + "\n"
        with self._lock:
            self._fh.write(line)

    def flush(self) -> None:
        with self._lock:
            self._fh.flush()

    def close(self) -> None:
        with self._lock:
            self._fh.flush()
            self._fh.close()


class LifecycleTracker:
    """Thread-safe tracker of sandbox create/terminate timestamps and live pool."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._all_created: set[str] = set()
        self._terminated_ok: set[str] = set()
        self._live_ids: list[str] = []
        self._live_pos: dict[str, int] = {}
        # job_id -> [create_done_s, term_start_s | None] for measurement-relevant ids
        self._active_windows: dict[str, list[float | None]] = {}

    def record_history_created(self, job_id: str) -> None:
        with self._lock:
            self._all_created.add(job_id)

    def record_created_live(self, job_id: str) -> float:
        with self._lock:
            done_s = time.monotonic()
            self._all_created.add(job_id)
            if job_id not in self._live_pos:
                self._live_pos[job_id] = len(self._live_ids)
                self._live_ids.append(job_id)
            self._active_windows[job_id] = [done_s, None]
            return done_s

    def pick_live_id(self, rng: random.Random) -> str | None:
        with self._lock:
            if not self._live_ids:
                return None
            return self._live_ids[rng.randrange(len(self._live_ids))]

    def claim_live_for_terminate(self, rng: random.Random) -> tuple[str | None, float]:
        with self._lock:
            if not self._live_ids:
                return None, time.monotonic()
            idx = rng.randrange(len(self._live_ids))
            job_id = self._live_ids[idx]
            last = self._live_ids.pop()
            if idx < len(self._live_ids):
                self._live_ids[idx] = last
                self._live_pos[last] = idx
            del self._live_pos[job_id]
            term_start_s = time.monotonic()
            win = self._active_windows.get(job_id)
            if win is not None and win[1] is None:
                win[1] = term_start_s
            return job_id, term_start_s

    def mark_term_started(self, job_id: str) -> float:
        with self._lock:
            idx = self._live_pos.pop(job_id, None)
            if idx is not None:
                last = self._live_ids.pop()
                if idx < len(self._live_ids):
                    self._live_ids[idx] = last
                    self._live_pos[last] = idx
            term_start_s = time.monotonic()
            win = self._active_windows.get(job_id)
            if win is not None and win[1] is None:
                win[1] = term_start_s
            return term_start_s

    def record_terminated_ok(self, job_id: str) -> None:
        with self._lock:
            self._terminated_ok.add(job_id)

    def required_live_ids(self, req_send_s: float, resp_done_s: float) -> list[str]:
        with self._lock:
            required: list[str] = []
            for jid, win in self._active_windows.items():
                create_done = win[0]
                term_start = win[1]
                if (
                    create_done is not None
                    and create_done < req_send_s
                    and (term_start is None or term_start > resp_done_s)
                ):
                    required.append(jid)
            return required

    def unterminated_ids(self) -> list[str]:
        with self._lock:
            return sorted(self._all_created - self._terminated_ok)

    def counts(self) -> tuple[int, int]:
        with self._lock:
            return len(self._all_created), len(self._terminated_ok)


def is_exited_entry(entry: Mapping[str, Any]) -> bool:
    if entry.get("exit") is not None:
        return True
    state = str(entry.get("state", "")).lower()
    return state in ("exited", "stopped", "terminated", "failed")


def check_list_consistency(
    sandboxes: list[Mapping[str, Any]],
    required_live: list[str],
) -> tuple[list[tuple[str, str, int]], int]:
    """Return (violations[(job_id, kind, count)], exited_count)."""
    total_counts: dict[str, int] = {}
    non_exited_ids: set[str] = set()
    exited_count = 0

    for entry in sandboxes:
        if not isinstance(entry, Mapping):
            continue
        jid = entry.get("job_id") or entry.get("sandbox_id")
        if not isinstance(jid, str):
            continue
        total_counts[jid] = total_counts.get(jid, 0) + 1
        if is_exited_entry(entry):
            exited_count += 1
        else:
            non_exited_ids.add(jid)

    violations: list[tuple[str, str, int]] = []
    for jid, cnt in total_counts.items():
        if cnt > 1:
            violations.append((jid, "duplicate", cnt))

    for jid in required_live:
        if jid not in non_exited_ids:
            violations.append((jid, "missing", 0))

    return violations, exited_count


def _wait_until(target_s: float, stop_event: threading.Event) -> bool:
    while not stop_event.is_set():
        rem = target_s - time.monotonic()
        if rem <= 0.0:
            return True
        stop_event.wait(rem)
    return False


def compute_churn_schedule(
    t_start: float,
    duration: float,
    event_rate: float,
    burst_factor: float,
    burst_seconds: float,
) -> tuple[list[tuple[float, bool]], float]:
    """Build open-loop event timestamps (t_s, in_burst) over [t_start, t_start+duration]."""
    if event_rate <= 0.0 or duration <= 0.0:
        return [], 0.0
    t_end = t_start + duration
    t_mid = t_start + duration / 2.0
    eff_burst = burst_factor if (burst_seconds > 0.0 and burst_factor > 1.0) else 1.0
    b_start = t_mid
    b_end = min(t_end, t_mid + burst_seconds) if eff_burst > 1.0 else t_mid

    d1 = b_start - t_start
    d2 = b_end - b_start
    d3 = t_end - b_end
    e1 = event_rate * d1
    e2 = event_rate * eff_burst * d2
    e3 = event_rate * d3
    total_e = e1 + e2 + e3

    events: list[tuple[float, bool]] = []
    k = 0
    while True:
        x = k + 0.5
        if x >= total_e:
            break
        if x < e1:
            t_ev = t_start + x / event_rate
            in_burst = False
        elif x < e1 + e2:
            t_ev = b_start + (x - e1) / (event_rate * eff_burst)
            in_burst = True
        else:
            t_ev = b_end + (x - e1 - e2) / event_rate
            in_burst = False
        events.append((t_ev, in_burst))
        k += 1
    return events, (total_e / duration)


def _terminate_with_retry(
    client: Any,
    api_error_cls: type[Exception],
    job_id: str,
    attempts: int = 3,
) -> None:
    delay = 0.05
    for idx in range(attempts):
        try:
            client.terminate_sandbox(job_id)
            return
        except api_error_cls as exc:
            status = getattr(exc, "status", None)
            if status in (409, 502, 503) and idx + 1 < attempts:
                time.sleep(delay)
                delay *= 2.0
                continue
            raise
        except Exception:
            if idx + 1 < attempts:
                time.sleep(delay)
                delay *= 2.0
                continue
            raise


def _platform_no_hostname() -> str:
    return f"{platform.system()}-{platform.release()}-{platform.machine()}"


@dataclass(frozen=True)
class LoadConfig:
    out: str
    resources: int = 10
    viewers: int = 1
    duration: float = 10.0
    interval: float = 2.0
    detail_per_poll: int = 1
    check_viewers: int | None = None
    event_rate: float = 0.0
    burst_factor: float = 1.0
    burst_seconds: float = 0.0
    history: int = 0
    seed: int = 1
    seed_concurrency: int = 16
    churn_concurrency: int = 16
    timeout: float = 30.0


def run_load(
    config: LoadConfig,
    *,
    api_url: str | None = None,
    api_key: str | None = None,
    on_phase: Callable[[str], None] | None = None,
    install_sigint_handler: bool = False,
) -> dict[str, Any]:
    Client, resolve_api_url, resolve_api_key, ApiError = _import_rvisor()
    resolved_url = resolve_api_url(api_url)
    parsed = urllib.parse.urlsplit(resolved_url)
    if parsed.scheme.lower() not in ("http", "https"):
        raise ValueError(f"dashboard load requires an http(s) API URL, got {resolved_url!r}")
    resolved_key = resolve_api_key(api_key)

    pool_size = max(16, config.seed_concurrency, config.churn_concurrency)
    client = Client(
        url=resolved_url,
        api_key=resolved_key,
        timeout=config.timeout,
        pool_size=pool_size,
        keep_alive=True,
    )
    writer = _JsonlWriter(config.out)
    tracker = LifecycleTracker()
    stop_event = threading.Event()
    master_rng = random.Random(config.seed)

    meta = {
        "type": "meta",
        "args": {
            "resources": config.resources,
            "viewers": config.viewers,
            "duration": config.duration,
            "interval": config.interval,
            "detail_per_poll": config.detail_per_poll,
            "check_viewers": config.check_viewers,
            "event_rate": config.event_rate,
            "burst_factor": config.burst_factor,
            "burst_seconds": config.burst_seconds,
            "history": config.history,
            "seed": config.seed,
            "seed_concurrency": config.seed_concurrency,
            "churn_concurrency": config.churn_concurrency,
            "timeout": config.timeout,
        },
        "seed": config.seed,
        "python_version": platform.python_version(),
        "platform": _platform_no_hostname(),
        "utc_start": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
        "monotonic_start_s": time.monotonic(),
    }
    writer.write(meta)

    prev_sigint = None
    if install_sigint_handler and threading.current_thread() is threading.main_thread():
        def _handle_sigint(_signum: int, _frame: Any) -> None:
            stop_event.set()

        prev_sigint = signal.getsignal(signal.SIGINT)
        signal.signal(signal.SIGINT, _handle_sigint)

    history_created = 0
    history_terminated = 0
    seeded_count = 0
    measure_start_s = 0.0
    measure_end_s = 0.0
    first_list_exited: int | None = None
    first_list_lock = threading.Lock()
    workers_skip_lock = threading.Lock()
    workers_skipped = False

    churn_intended_events = 0
    churn_intended_rate = 0.0
    churn_stats_lock = threading.Lock()
    churn_attempted = 0
    churn_succeeded = 0
    churn_failed = 0

    viewer_threads: list[threading.Thread] = []
    churn_threads: list[threading.Thread] = []
    churn_queue: queue.Queue[tuple[int, str, float, bool] | None] = queue.Queue()
    run_error: str | None = None

    def _create_history_one() -> bool:
        if stop_event.is_set():
            return False
        info = client.create_sandbox()
        jid = info.job_id
        tracker.record_history_created(jid)
        _terminate_with_retry(client, ApiError, jid)
        tracker.record_terminated_ok(jid)
        return True

    def _seed_one() -> bool:
        if stop_event.is_set():
            return False
        info = client.create_sandbox()
        tracker.record_created_live(info.job_id)
        return True

    def _record_first_exited(exited_count: int) -> None:
        nonlocal first_list_exited
        with first_list_lock:
            if first_list_exited is None:
                first_list_exited = exited_count

    def _viewer_loop(viewer_idx: int, viewer_seed: int, t_start: float, t_end: float) -> None:
        nonlocal workers_skipped
        rng = random.Random(viewer_seed)
        vclient = _ViewerClient(resolved_url, resolved_key, config.timeout)
        phase = (viewer_idx / max(1, config.viewers)) * config.interval
        poll_idx = 0
        try:
            while not stop_event.is_set():
                intended_t = t_start + phase + poll_idx * config.interval
                if intended_t >= t_end or time.monotonic() >= t_end:
                    break
                if not _wait_until(intended_t, stop_event):
                    break
                if time.monotonic() >= t_end:
                    break

                # 1. GET /v1/frontend/sandboxes
                status, body, wire_b, send_s, done_s, err = vclient.get("/v1/frontend/sandboxes")
                rec: dict[str, Any] = {
                    "type": "request",
                    "viewer": viewer_idx,
                    "poll": poll_idx,
                    "route": "sandboxes_list",
                    "path": "/v1/frontend/sandboxes",
                    "intended_send_s": intended_t,
                    "actual_send_s": send_s,
                    "done_s": done_s,
                    "lateness_s": max(0.0, send_s - intended_t),
                    "actual_latency_s": done_s - send_s,
                    "intended_latency_s": done_s - intended_t,
                    "status": status,
                    "bytes": wire_b,
                    "error": err,
                }
                checked = config.check_viewers is None or viewer_idx < config.check_viewers
                rec["checked"] = checked
                if status == 200 and err is None and checked:
                    try:
                        payload = json.loads(body.decode("utf-8"))
                        items = payload.get("sandboxes")
                        if isinstance(items, list):
                            required = tracker.required_live_ids(send_s, done_s)
                            violations, exited_count = check_list_consistency(items, required)
                            rec["sandbox_count"] = len(items)
                            rec["exited_count"] = exited_count
                            _record_first_exited(exited_count)
                            for jid, kind, cnt in violations:
                                writer.write(
                                    {
                                        "type": "violation",
                                        "job_id": jid,
                                        "kind": kind,
                                        "count": cnt,
                                        "viewer": viewer_idx,
                                        "poll": poll_idx,
                                        "intended_send_s": intended_t,
                                        "actual_send_s": send_s,
                                        "done_s": done_s,
                                    }
                                )
                        else:
                            rec["error"] = "missing sandboxes list"
                    except Exception as exc:
                        rec["error"] = f"decode_error: {exc}"
                elif err is None and not (200 <= status < 300):
                    rec["error"] = f"http_{status}"
                writer.write(rec)

                if stop_event.is_set():
                    break

                # 2. GET /v1/frontend/workers (skip after HTTP 403)
                with workers_skip_lock:
                    skip_workers = workers_skipped
                if not skip_workers:
                    status, _body, wire_b, send_s, done_s, err = vclient.get(
                        "/v1/frontend/workers"
                    )
                    w_err = err
                    if w_err is None and not (200 <= status < 300):
                        w_err = f"http_{status}"
                    writer.write(
                        {
                            "type": "request",
                            "viewer": viewer_idx,
                            "poll": poll_idx,
                            "route": "workers_list",
                            "path": "/v1/frontend/workers",
                            "intended_send_s": intended_t,
                            "actual_send_s": send_s,
                            "done_s": done_s,
                            "lateness_s": max(0.0, send_s - intended_t),
                            "actual_latency_s": done_s - send_s,
                            "intended_latency_s": done_s - intended_t,
                            "status": status,
                            "bytes": wire_b,
                            "error": w_err,
                        }
                    )
                    if status == 403:
                        should_log_skip = False
                        with workers_skip_lock:
                            if not workers_skipped:
                                workers_skipped = True
                                should_log_skip = True
                        if should_log_skip:
                            writer.write(
                                {
                                    "type": "route_skip",
                                    "route": "workers_list",
                                    "status": 403,
                                    "reason": "http_403_forbidden",
                                    "time_s": done_s,
                                }
                            )

                # 3. D single-sandbox detail reads
                for _ in range(config.detail_per_poll):
                    if stop_event.is_set():
                        break
                    jid = tracker.pick_live_id(rng)
                    if jid is None:
                        break
                    dpath = f"/v1/frontend/sandboxes/{jid}"
                    status, _body, wire_b, send_s, done_s, err = vclient.get(dpath)
                    d_err = err
                    if d_err is None and not (200 <= status < 300):
                        d_err = f"http_{status}"
                    writer.write(
                        {
                            "type": "request",
                            "viewer": viewer_idx,
                            "poll": poll_idx,
                            "route": "sandbox_detail",
                            "path": dpath,
                            "intended_send_s": intended_t,
                            "actual_send_s": send_s,
                            "done_s": done_s,
                            "lateness_s": max(0.0, send_s - intended_t),
                            "actual_latency_s": done_s - send_s,
                            "intended_latency_s": done_s - intended_t,
                            "status": status,
                            "bytes": wire_b,
                            "error": d_err,
                        }
                    )

                poll_idx += 1
        finally:
            vclient.close()

    def _churn_worker(worker_seed: int, t_end: float) -> None:
        nonlocal churn_attempted, churn_succeeded, churn_failed
        rng = random.Random(worker_seed)
        while True:
            item = churn_queue.get()
            if item is None:
                return
            seq, op, intended_t, in_burst = item
            if stop_event.is_set() or time.monotonic() >= t_end:
                continue
            actual_send_s = time.monotonic()
            job_id: str | None = None
            ok = False
            err_msg: str | None = None
            actual_op = op
            try:
                if op == "terminate":
                    picked, term_start_s = tracker.claim_live_for_terminate(rng)
                    if picked is not None:
                        job_id = picked
                        actual_send_s = term_start_s
                        client.terminate_sandbox(job_id)
                        tracker.record_terminated_ok(job_id)
                        ok = True
                    else:
                        actual_op = "create"
                        actual_send_s = time.monotonic()
                        info = client.create_sandbox()
                        job_id = info.job_id
                        tracker.record_created_live(job_id)
                        ok = True
                else:
                    info = client.create_sandbox()
                    job_id = info.job_id
                    tracker.record_created_live(job_id)
                    ok = True
            except Exception as exc:
                err_msg = f"{type(exc).__name__}: {exc}"
            done_s = time.monotonic()
            with churn_stats_lock:
                churn_attempted += 1
                if ok:
                    churn_succeeded += 1
                else:
                    churn_failed += 1
            writer.write(
                {
                    "type": "churn",
                    "seq": seq,
                    "op": actual_op,
                    "job_id": job_id,
                    "in_burst": in_burst,
                    "intended_send_s": intended_t,
                    "actual_send_s": actual_send_s,
                    "done_s": done_s,
                    "lateness_s": max(0.0, actual_send_s - intended_t),
                    "actual_latency_s": done_s - actual_send_s,
                    "intended_latency_s": done_s - intended_t,
                    "ok": ok,
                    "error": err_msg,
                }
            )

    def _churn_scheduler(
        schedule: list[tuple[float, bool]], t_end: float, n_workers: int
    ) -> None:
        try:
            for seq, (intended_t, in_burst) in enumerate(schedule):
                if stop_event.is_set() or time.monotonic() >= t_end:
                    break
                if not _wait_until(intended_t, stop_event):
                    break
                if time.monotonic() >= t_end:
                    break
                op = "create" if (seq % 2 == 0) else "terminate"
                churn_queue.put((seq, op, intended_t, in_burst))
        finally:
            for _ in range(n_workers):
                churn_queue.put(None)

    try:
        # Phase 1: history (create + terminate H sandboxes before measuring)
        if config.history > 0 and not stop_event.is_set():
            with ThreadPoolExecutor(max_workers=config.seed_concurrency) as pool:
                futs = [pool.submit(_create_history_one) for _ in range(config.history)]
                try:
                    for fut in as_completed(futs):
                        if fut.result():
                            history_created += 1
                            history_terminated += 1
                except BaseException:
                    stop_event.set()
                    raise
        if on_phase is not None:
            on_phase("after_history")

        # Phase 2: seed N live sandboxes
        if config.resources > 0 and not stop_event.is_set():
            with ThreadPoolExecutor(max_workers=config.seed_concurrency) as pool:
                futs = [pool.submit(_seed_one) for _ in range(config.resources)]
                try:
                    for fut in as_completed(futs):
                        if fut.result():
                            seeded_count += 1
                except BaseException:
                    stop_event.set()
                    raise
        if on_phase is not None:
            on_phase("after_seed")

        # Phase 3: measurement
        if not stop_event.is_set():
            measure_start_s = time.monotonic()
            t_end = measure_start_s + config.duration

            if on_phase is not None:
                on_phase("before_measure")

            schedule, churn_intended_rate = compute_churn_schedule(
                measure_start_s,
                config.duration,
                config.event_rate,
                config.burst_factor,
                config.burst_seconds,
            )
            churn_intended_events = len(schedule)

            if churn_intended_events > 0:
                n_cw = max(1, config.churn_concurrency)
                for _ in range(n_cw):
                    wseed = master_rng.getrandbits(64)
                    t = threading.Thread(
                        target=_churn_worker, args=(wseed, t_end), daemon=True
                    )
                    churn_threads.append(t)
                    t.start()
                sched_t = threading.Thread(
                    target=_churn_scheduler, args=(schedule, t_end, n_cw), daemon=True
                )
                churn_threads.append(sched_t)
                sched_t.start()

            for v_idx in range(config.viewers):
                vseed = master_rng.getrandbits(64)
                t = threading.Thread(
                    target=_viewer_loop,
                    args=(v_idx, vseed, measure_start_s, t_end),
                    daemon=True,
                )
                viewer_threads.append(t)
                t.start()

            _wait_until(t_end, stop_event)
            stop_event.set()
            for t in viewer_threads:
                t.join()
            for t in churn_threads:
                t.join()
            measure_end_s = time.monotonic()
    except BaseException as exc:
        run_error = f"{type(exc).__name__}: {exc}"
        raise
    finally:
        stop_event.set()
        for t in viewer_threads:
            t.join()
        for t in churn_threads:
            t.join()

        # Guaranteed cleanup of every sandbox created by this run.
        remaining = tracker.unterminated_ids()
        cleanup_errors = 0
        if remaining:
            def _cleanup_one(jid: str) -> bool:
                tracker.mark_term_started(jid)
                try:
                    _terminate_with_retry(client, ApiError, jid, attempts=3)
                    tracker.record_terminated_ok(jid)
                    return True
                except Exception:
                    return False

            with ThreadPoolExecutor(max_workers=config.seed_concurrency) as pool:
                for ok in pool.map(_cleanup_one, remaining):
                    if not ok:
                        cleanup_errors += 1

        created_total, terminated_total = tracker.counts()
        still_remaining = len(tracker.unterminated_ids())
        dur_actual = (
            max(0.0, measure_end_s - measure_start_s) if measure_start_s > 0.0 else 0.0
        )
        achieved_rate = (churn_succeeded / dur_actual) if dur_actual > 0.0 else 0.0
        complete = {
            "type": "complete",
            "measure_start_s": measure_start_s,
            "measure_end_s": measure_end_s,
            "duration_actual_s": dur_actual,
            "seeded_count": seeded_count,
            "history_created": history_created,
            "history_terminated": history_terminated,
            "first_list_exited_entries": first_list_exited,
            "churn_intended_events": churn_intended_events,
            "churn_intended_rate_per_s": churn_intended_rate,
            "churn_attempted_events": churn_attempted,
            "churn_succeeded_events": churn_succeeded,
            "churn_failed_events": churn_failed,
            "churn_achieved_rate_per_s": achieved_rate,
            "cleanup_created_total": created_total,
            "cleanup_terminated_total": terminated_total,
            "cleanup_remaining": still_remaining,
            "cleanup_all_terminated": still_remaining == 0,
            "cleanup_errors": cleanup_errors,
            "error": run_error,
        }
        writer.write(complete)
        writer.close()
        client.close()
        if prev_sigint is not None:
            signal.signal(signal.SIGINT, prev_sigint)

    return complete


def _non_neg_int(val: str) -> int:
    n = int(val)
    if n < 0:
        raise argparse.ArgumentTypeError(f"must be >= 0, got {val}")
    return n


def _pos_int(val: str) -> int:
    n = int(val)
    if n <= 0:
        raise argparse.ArgumentTypeError(f"must be > 0, got {val}")
    return n


def _non_neg_float(val: str) -> float:
    x = float(val)
    if not math.isfinite(x) or x < 0.0:
        raise argparse.ArgumentTypeError(f"must be finite and >= 0, got {val}")
    return x


def _pos_float(val: str) -> float:
    x = float(val)
    if not math.isfinite(x) or x <= 0.0:
        raise argparse.ArgumentTypeError(f"must be finite and > 0, got {val}")
    return x


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description=(
            "Measure dashboard read-path load on /v1/frontend/* against a live rvisor API "
            "(URL from RVISOR_API_URL, bearer key from RVISOR_API_KEY / RVISOR_API_KEY_FILE)."
        )
    )
    p.add_argument("--out", required=True, help="Output JSONL file path.")
    p.add_argument(
        "--resources", type=_non_neg_int, default=10, help="Live sandboxes to seed (default: 10)."
    )
    p.add_argument(
        "--viewers", type=_non_neg_int, default=1, help="Concurrent open-loop viewers (default: 1)."
    )
    p.add_argument(
        "--duration", type=_pos_float, default=10.0, help="Measurement duration in seconds (default: 10.0)."
    )
    p.add_argument(
        "--interval",
        type=_pos_float,
        default=2.0,
        help="Per-viewer polling interval in seconds (default: 2.0).",
    )
    p.add_argument(
        "--detail-per-poll",
        type=_non_neg_int,
        default=1,
        help="Single-sandbox detail reads per poll (default: 1).",
    )
    p.add_argument(
        "--check-viewers",
        type=_non_neg_int,
        default=None,
        help="Parse and check list bodies on only the first C viewers; the rest "
        "time and count bytes without parsing (default: all viewers).",
    )
    p.add_argument(
        "--event-rate",
        type=_non_neg_float,
        default=0.0,
        help="Open-loop churn events/s alternating create/terminate (default: 0.0).",
    )
    p.add_argument(
        "--burst-factor",
        type=_pos_float,
        default=1.0,
        help="Rate multiplier during midpoint burst window (default: 1.0).",
    )
    p.add_argument(
        "--burst-seconds",
        type=_non_neg_float,
        default=0.0,
        help="Midpoint burst window length in seconds (default: 0.0).",
    )
    p.add_argument(
        "--history",
        type=_non_neg_int,
        default=0,
        help="Extra sandboxes created and terminated before measurement (default: 0).",
    )
    p.add_argument("--seed", type=int, default=1, help="RNG seed (default: 1).")
    p.add_argument(
        "--seed-concurrency",
        type=_pos_int,
        default=16,
        help="Bounded concurrency for history, seeding, and cleanup (default: 16).",
    )
    p.add_argument(
        "--churn-concurrency",
        type=_pos_int,
        default=16,
        help="Bounded worker threads for open-loop churn (default: 16).",
    )
    p.add_argument(
        "--timeout",
        type=_pos_float,
        default=30.0,
        help="Per-request HTTP timeout in seconds (default: 30.0).",
    )
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.burst_factor < 1.0:
        raise SystemExit("--burst-factor must be >= 1.0")
    cfg = LoadConfig(
        out=args.out,
        resources=args.resources,
        viewers=args.viewers,
        duration=args.duration,
        interval=args.interval,
        detail_per_poll=args.detail_per_poll,
        check_viewers=args.check_viewers,
        event_rate=args.event_rate,
        burst_factor=args.burst_factor,
        burst_seconds=args.burst_seconds,
        history=args.history,
        seed=args.seed,
        seed_concurrency=args.seed_concurrency,
        churn_concurrency=args.churn_concurrency,
        timeout=args.timeout,
    )
    complete = run_load(cfg, install_sigint_handler=True)
    return 0 if complete.get("cleanup_all_terminated") else 1


if __name__ == "__main__":
    raise SystemExit(main())
