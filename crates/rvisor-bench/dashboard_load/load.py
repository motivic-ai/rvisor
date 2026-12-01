#!/usr/bin/env python3
"""Synthetic dashboard read-path load harness for rvisor /v1/frontend/* routes."""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
import http.client
import json
import math
import os
from pathlib import Path
import platform
import queue
import random
import select
import signal
import socket
import ssl
import sys
import threading
import time
from typing import Any, Callable, Mapping
import urllib.parse

_SEED_MAX_RETRIES = 5
_SEED_RETRY_BASE_S = 0.2


def _import_rvisor() -> tuple[Any, Any, Any, Any, Any, Any]:
    try:
        from rvisor.client import Client, generate_request_id, resolve_api_key, resolve_api_url
        from rvisor.errors import ApiError, TransportError
    except ModuleNotFoundError:
        sdk_src = Path(__file__).resolve().parents[3] / "python" / "src"
        if sdk_src.is_dir() and str(sdk_src) not in sys.path:
            sys.path.insert(0, str(sdk_src))
        from rvisor.client import Client, generate_request_id, resolve_api_key, resolve_api_url
        from rvisor.errors import ApiError, TransportError
    return Client, generate_request_id, resolve_api_url, resolve_api_key, ApiError, TransportError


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


class _NoDelayMixin:
    response_class = _CountingHTTPResponse

    def connect(self) -> None:
        super().connect()  # type: ignore[misc]
        sock = getattr(self, "sock", None)
        if sock is not None:
            try:
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass


class _CountingHTTPConnection(_NoDelayMixin, http.client.HTTPConnection):
    pass


class _CountingHTTPSConnection(_NoDelayMixin, http.client.HTTPSConnection):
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
        conn = self._ensure_conn()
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
        except Exception as exc:
            self.close()
            return 0, b"", 0, send_s, time.monotonic(), f"{type(exc).__name__}: {exc}"


class _JsonlWriter:
    def __init__(self, path: str | Path) -> None:
        self._lock = threading.Lock()
        self._fh = open(path, "w", encoding="utf-8")

    def write(self, record: Mapping[str, Any]) -> None:
        line = json.dumps(record, separators=(",", ":")) + "\n"
        with self._lock:
            self._fh.write(line)

    def close(self) -> None:
        with self._lock:
            self._fh.flush()
            self._fh.close()


class LifecycleTracker:
    """Thread-safe tracker of sandbox create/terminate timestamps, live pool, and in-doubt creates."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._all_created: set[str] = set()
        self._terminated_ok: set[str] = set()
        self._in_doubt: set[str] = set()
        self._live_ids: list[str] = []
        self._live_pos: dict[str, int] = {}
        # job_id -> [create_done_s, term_start_s | None] for measurement-relevant ids
        self._active_windows: dict[str, list[float | None]] = {}

    def register_in_doubt(self, request_id: str) -> None:
        with self._lock:
            self._in_doubt.add(request_id)

    def clear_in_doubt(self, request_id: str) -> None:
        with self._lock:
            self._in_doubt.discard(request_id)

    def in_doubt_ids(self) -> list[str]:
        with self._lock:
            return sorted(self._in_doubt)

    def record_history_created(self, job_id: str, *, request_id: str | None = None) -> None:
        with self._lock:
            if request_id is not None:
                self._in_doubt.discard(request_id)
            self._all_created.add(job_id)

    def record_created_live(self, job_id: str, *, request_id: str | None = None) -> float:
        with self._lock:
            done_s = time.monotonic()
            if request_id is not None:
                self._in_doubt.discard(request_id)
            self._all_created.add(job_id)
            if job_id not in self._live_pos:
                self._live_pos[job_id] = len(self._live_ids)
                self._live_ids.append(job_id)
            self._active_windows[job_id] = [done_s, None]
            return done_s

    def resolve_in_doubt_created(self, request_id: str, job_id: str) -> bool:
        """Move an in-doubt create to known created, returning True if it still needs termination."""
        with self._lock:
            self._in_doubt.discard(request_id)
            self._all_created.add(job_id)
            self._remove_live_locked(job_id)
            return job_id not in self._terminated_ok

    def pick_live_id(self, rng: random.Random) -> str | None:
        with self._lock:
            if not self._live_ids:
                return None
            return self._live_ids[rng.randrange(len(self._live_ids))]

    def _remove_live_locked(self, job_id: str) -> float:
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

    def claim_live_for_terminate(self, rng: random.Random) -> tuple[str | None, float]:
        with self._lock:
            if not self._live_ids:
                return None, time.monotonic()
            job_id = self._live_ids[rng.randrange(len(self._live_ids))]
            return job_id, self._remove_live_locked(job_id)

    def mark_term_started(self, job_id: str) -> float:
        with self._lock:
            return self._remove_live_locked(job_id)

    def record_terminated_ok(self, job_id: str) -> None:
        with self._lock:
            self._terminated_ok.add(job_id)

    def required_live_ids(self, req_send_s: float, resp_done_s: float) -> list[str]:
        with self._lock:
            return [
                jid
                for jid, (create_done, term_start) in self._active_windows.items()
                if create_done is not None
                and create_done < req_send_s
                and (term_start is None or term_start > resp_done_s)
            ]

    def unterminated_ids(self) -> list[str]:
        with self._lock:
            return sorted(self._all_created - self._terminated_ok)

    def counts(self) -> tuple[int, int]:
        with self._lock:
            return len(self._all_created), len(self._terminated_ok)


def is_exited_entry(entry: Mapping[str, Any]) -> bool:
    if entry.get("exit") is not None:
        return True
    return str(entry.get("state", "")).lower() in ("exited", "stopped", "terminated", "failed")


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

    violations = [(jid, "duplicate", cnt) for jid, cnt in total_counts.items() if cnt > 1]
    violations.extend((jid, "missing", 0) for jid in required_live if jid not in non_exited_ids)
    return violations, exited_count


class _StopEvent:
    """Signal-safe, lock-free stop event backed by a level-triggered non-blocking pipe."""

    def __init__(self) -> None:
        self._flag = False
        self._r_fd, self._w_fd = os.pipe()
        os.set_blocking(self._r_fd, False)
        os.set_blocking(self._w_fd, False)
        self._closed = False

    def is_set(self) -> bool:
        return self._flag

    def set(self) -> None:
        was_set = self._flag
        self._flag = True
        if not was_set and not self._closed:
            try:
                os.write(self._w_fd, b"\x01")
            except OSError:
                pass

    def wait(self, timeout: float | None = None) -> bool:
        if self._flag:
            return True
        if timeout is not None and timeout <= 0.0:
            return self._flag
        try:
            if hasattr(select, "poll"):
                poller = select.poll()
                poller.register(self._r_fd, select.POLLIN)
                poller.poll(None if timeout is None else timeout * 1000.0)
            else:
                select.select([self._r_fd], [], [], timeout)
        except (OSError, ValueError):
            pass
        return self._flag

    def close(self) -> None:
        self._flag = True
        if self._closed:
            return
        self._closed = True
        for fd in (self._w_fd, self._r_fd):
            try:
                os.close(fd)
            except OSError:
                pass


def _wait_until(target_s: float, stop_event: _StopEvent | threading.Event) -> bool:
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

    e1 = event_rate * (b_start - t_start)
    e2 = event_rate * eff_burst * (b_end - b_start)
    total_e = e1 + e2 + event_rate * (t_end - b_end)

    events: list[tuple[float, bool]] = []
    k = 0
    while (x := k + 0.5) < total_e:
        if x < e1:
            events.append((t_start + x / event_rate, False))
        elif x < e1 + e2:
            events.append((b_start + (x - e1) / (event_rate * eff_burst), True))
        else:
            events.append((b_end + (x - e1 - e2) / event_rate, False))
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
            if getattr(exc, "status", None) in (409, 502, 503) and idx + 1 < attempts:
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


def _is_definitive_create_rejection(
    exc: Exception,
    api_error_cls: type[Exception],
) -> bool:
    """True when an HTTP 4xx error on the first attempt guarantees no sandbox was committed."""
    if not isinstance(exc, api_error_cls):
        return False
    status = getattr(exc, "status", None)
    return isinstance(status, int) and 400 <= status < 500 and status not in (408, 409, 429)


def _resolve_in_doubt_create(
    client: Any,
    api_error_cls: type[Exception],
    request_id: str,
    attempts: int = 3,
) -> str:
    """Re-send an in-doubt create with the same request_id/Idempotency-Key to learn its job_id."""
    delay = 0.05
    for idx in range(attempts):
        try:
            return str(client.create_sandbox(request_id=request_id).job_id)
        except api_error_cls as exc:
            if (
                getattr(exc, "status", None) in (408, 409, 429, 500, 502, 503, 504)
                and idx + 1 < attempts
            ):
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
    raise RuntimeError(f"failed to resolve in-doubt create {request_id}")


def _make_request_record(
    viewer: int,
    poll: int,
    route: str,
    path: str,
    intended_t: float,
    res: tuple[int, bytes, int, float, float, str | None],
    *,
    primary: bool = False,
) -> dict[str, Any]:
    status, _body, wire_bytes, send_s, done_s, error = res
    err = error if error is not None else (None if 200 <= status < 300 else f"http_{status}")
    rec: dict[str, Any] = {
        "type": "request",
        "viewer": viewer,
        "poll": poll,
        "route": route,
        "path": path,
        "actual_send_s": send_s,
        "done_s": done_s,
        "actual_latency_s": done_s - send_s,
        "status": status,
        "bytes": wire_bytes,
        "error": err,
    }
    if primary:
        rec["intended_send_s"] = intended_t
        rec["lateness_s"] = max(0.0, send_s - intended_t)
        rec["intended_latency_s"] = done_s - intended_t
    else:
        rec["poll_offset_s"] = send_s - intended_t
    return rec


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
    install_signal_handlers: bool = False,
) -> dict[str, Any]:
    Client, generate_request_id, resolve_api_url, resolve_api_key, ApiError, TransportError = (
        _import_rvisor()
    )
    resolved_url = resolve_api_url(api_url)
    if urllib.parse.urlsplit(resolved_url).scheme.lower() not in ("http", "https"):
        raise ValueError(f"dashboard load requires an http(s) API URL, got {resolved_url!r}")
    resolved_key = resolve_api_key(api_key)

    client = Client(
        url=resolved_url,
        api_key=resolved_key,
        timeout=config.timeout,
        pool_size=max(16, config.seed_concurrency, config.churn_concurrency),
        keep_alive=True,
    )
    writer = _JsonlWriter(config.out)
    tracker = LifecycleTracker()
    stop_event = _StopEvent()
    master_rng = random.Random(config.seed)

    writer.write(
        {
            "type": "meta",
            "args": {k: v for k, v in asdict(config).items() if k != "out"},
            "python_version": platform.python_version(),
            "platform": _platform_no_hostname(),
            "utc_start": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
            "monotonic_start_s": time.monotonic(),
        }
    )

    prev_signals: dict[int, Any] = {}
    interrupted_signal: int | None = None
    if install_signal_handlers and threading.current_thread() is threading.main_thread():
        def _handle_stop(signum: int, _frame: Any) -> None:
            nonlocal interrupted_signal
            if interrupted_signal is None:
                interrupted_signal = signum
            stop_event.set()

        for sig in (signal.SIGINT, signal.SIGTERM):
            prev_signals[sig] = signal.getsignal(sig)
            signal.signal(sig, _handle_stop)

    history_created = 0
    history_terminated = 0
    seeded_count = 0
    seed_stats_lock = threading.Lock()
    seed_retries = 0
    seed_failures = 0

    measure_start_s = 0.0
    measure_end_s = 0.0
    cpu_start_s = 0.0
    cpu_end_s = 0.0
    t_end = 0.0

    first_list_exited: int | None = None
    first_list_lock = threading.Lock()
    workers_skip_lock = threading.Lock()
    workers_skipped = False
    auth_err_lock = threading.Lock()
    auth_errors = 0
    dropped_polls_lock = threading.Lock()
    dropped_polls = 0

    churn_intended_events = 0
    churn_intended_rate = 0.0
    churn_stats_lock = threading.Lock()
    churn_attempted = 0
    churn_succeeded = 0
    churn_failed = 0

    started_threads: list[threading.Thread] = []
    started_churn_workers = 0
    churn_queue: queue.Queue[tuple[int, str, float, bool] | None] = queue.Queue()
    run_error: str | None = None

    def _create_seed_sandbox() -> tuple[str, str] | None:
        nonlocal seed_retries, seed_failures
        if stop_event.is_set():
            return None
        req_id = generate_request_id()
        delay = _SEED_RETRY_BASE_S
        registered = False
        for attempt in range(_SEED_MAX_RETRIES + 1):
            if stop_event.is_set():
                return None
            if not registered:
                tracker.register_in_doubt(req_id)
                registered = True
            try:
                return req_id, client.create_sandbox(request_id=req_id).job_id
            except Exception as exc:
                if isinstance(exc, ApiError):
                    _note_status(exc.status)
                if attempt == 0 and _is_definitive_create_rejection(exc, ApiError):
                    tracker.clear_in_doubt(req_id)
                retryable = (
                    (isinstance(exc, ApiError) and exc.status == 503)
                    or isinstance(exc, (TransportError, OSError, http.client.HTTPException))
                )
                if not retryable or attempt >= _SEED_MAX_RETRIES:
                    with seed_stats_lock:
                        seed_failures += 1
                    raise
                if stop_event.is_set():
                    return None
                with seed_stats_lock:
                    seed_retries += 1
                if stop_event.wait(delay):
                    return None
                delay *= 2.0
        return None

    def _create_history_one() -> bool:
        created = _create_seed_sandbox()
        if created is None:
            return False
        req_id, jid = created
        tracker.record_history_created(jid, request_id=req_id)
        _terminate_with_retry(client, ApiError, jid)
        tracker.record_terminated_ok(jid)
        return True

    def _seed_one() -> bool:
        created = _create_seed_sandbox()
        if created is None:
            return False
        req_id, jid = created
        tracker.record_created_live(jid, request_id=req_id)
        return True

    def _record_first_exited(exited_count: int) -> None:
        nonlocal first_list_exited
        with first_list_lock:
            if first_list_exited is None:
                first_list_exited = exited_count

    def _note_status(status: int) -> None:
        nonlocal auth_errors
        if status == 401:
            with auth_err_lock:
                auth_errors += 1

    def _viewer_loop(viewer_idx: int, viewer_seed: int, t_start: float, window_end: float) -> None:
        nonlocal workers_skipped, dropped_polls
        rng = random.Random(viewer_seed)
        vclient = _ViewerClient(resolved_url, resolved_key, config.timeout)
        phase = (viewer_idx / max(1, config.viewers)) * config.interval
        want_check = config.check_viewers is None or viewer_idx < config.check_viewers
        poll_idx = 0
        try:
            while not stop_event.is_set():
                intended_t = t_start + phase + poll_idx * config.interval
                if intended_t >= window_end:
                    break
                if not _wait_until(intended_t, stop_event):
                    break
                if time.monotonic() >= window_end:
                    break

                # Send every HTTP request in the poll before parsing the list body.
                l_res = vclient.get("/v1/frontend/sandboxes")
                _note_status(l_res[0])

                if not stop_event.is_set():
                    with workers_skip_lock:
                        skip_workers = workers_skipped
                    if not skip_workers:
                        w_res = vclient.get("/v1/frontend/workers")
                        _note_status(w_res[0])
                        writer.write(
                            _make_request_record(
                                viewer_idx, poll_idx, "workers_list", "/v1/frontend/workers", intended_t, w_res
                            )
                        )
                        if w_res[0] == 403:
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
                                        "time_s": w_res[4],
                                    }
                                )

                for _ in range(config.detail_per_poll):
                    if stop_event.is_set():
                        break
                    jid = tracker.pick_live_id(rng)
                    if jid is None:
                        break
                    dpath = f"/v1/frontend/sandboxes/{jid}"
                    d_res = vclient.get(dpath)
                    _note_status(d_res[0])
                    writer.write(
                        _make_request_record(
                            viewer_idx, poll_idx, "sandbox_detail", dpath, intended_t, d_res
                        )
                    )

                l_status, l_body, _l_bytes, l_send, l_done, l_err = l_res
                list_rec = _make_request_record(
                    viewer_idx,
                    poll_idx,
                    "sandboxes_list",
                    "/v1/frontend/sandboxes",
                    intended_t,
                    l_res,
                    primary=True,
                )
                list_rec["checked"] = False
                if want_check and l_status == 200 and l_err is None:
                    try:
                        payload = json.loads(l_body.decode("utf-8"))
                        items = payload.get("sandboxes")
                        if isinstance(items, list):
                            required = tracker.required_live_ids(l_send, l_done)
                            violations, exited_count = check_list_consistency(items, required)
                            list_rec["checked"] = True
                            list_rec["sandbox_count"] = len(items)
                            list_rec["exited_count"] = exited_count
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
                                        "actual_send_s": l_send,
                                        "done_s": l_done,
                                    }
                                )
                        else:
                            list_rec["error"] = "missing sandboxes list"
                    except Exception as exc:
                        list_rec["error"] = f"decode_error: {exc}"
                writer.write(list_rec)
                poll_idx += 1
        finally:
            vclient.close()
            eff_end = min(time.monotonic(), window_end)
            rem_span = eff_end - (t_start + phase)
            if rem_span > 0.0:
                est_total = max(poll_idx, int(rem_span / config.interval))
                while (
                    est_total > poll_idx
                    and t_start + phase + (est_total - 1) * config.interval >= eff_end
                ):
                    est_total -= 1
                while t_start + phase + est_total * config.interval < eff_end:
                    est_total += 1
                dropped = est_total - poll_idx
                if dropped > 0:
                    with dropped_polls_lock:
                        dropped_polls += dropped

    def _churn_worker(worker_seed: int, window_end: float) -> None:
        nonlocal churn_attempted, churn_succeeded, churn_failed
        rng = random.Random(worker_seed)
        while True:
            item = churn_queue.get()
            if item is None:
                return
            seq, op, intended_t, in_burst = item
            if stop_event.is_set() or time.monotonic() >= window_end:
                continue
            actual_send_s = time.monotonic()
            job_id: str | None = None
            ok = False
            err_msg: str | None = None
            actual_op = op
            try:
                picked = None
                if op == "terminate":
                    picked, actual_send_s = tracker.claim_live_for_terminate(rng)
                if picked is not None:
                    job_id = picked
                    client.terminate_sandbox(job_id)
                    tracker.record_terminated_ok(job_id)
                else:
                    actual_op = "create"
                    req_id = generate_request_id()
                    tracker.register_in_doubt(req_id)
                    actual_send_s = time.monotonic()
                    try:
                        job_id = client.create_sandbox(request_id=req_id).job_id
                    except Exception as exc:
                        if _is_definitive_create_rejection(exc, ApiError):
                            tracker.clear_in_doubt(req_id)
                        raise
                    tracker.record_created_live(job_id, request_id=req_id)
                ok = True
            except Exception as exc:
                if isinstance(exc, ApiError):
                    _note_status(exc.status)
                err_msg = f"{type(exc).__name__}: {exc}"
            done_s = time.monotonic()
            with churn_stats_lock:
                churn_attempted += 1
                churn_succeeded += int(ok)
                churn_failed += int(not ok)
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
        schedule: list[tuple[float, bool]], window_end: float, n_workers: int
    ) -> None:
        try:
            for seq, (intended_t, in_burst) in enumerate(schedule):
                if stop_event.is_set() or time.monotonic() >= window_end:
                    break
                if not _wait_until(intended_t, stop_event) or time.monotonic() >= window_end:
                    break
                churn_queue.put((seq, "create" if (seq % 2 == 0) else "terminate", intended_t, in_burst))
        finally:
            for _ in range(n_workers):
                churn_queue.put(None)

    def _run_pool(count: int, fn: Callable[[], bool]) -> int:
        if count <= 0 or stop_event.is_set():
            return 0
        done = 0
        with ThreadPoolExecutor(
            max_workers=config.seed_concurrency,
            thread_name_prefix="dashboard-seed",
        ) as pool:
            futs = [pool.submit(fn) for _ in range(count)]
            try:
                for fut in as_completed(futs):
                    if fut.result():
                        done += 1
            except BaseException:
                stop_event.set()
                raise
        return done

    try:
        # Phase 1: history (create + terminate H sandboxes before measuring)
        history_created = history_terminated = _run_pool(config.history, _create_history_one)
        if on_phase is not None:
            on_phase("after_history")

        # Phase 2: seed N live sandboxes
        seeded_count = _run_pool(config.resources, _seed_one)
        if on_phase is not None:
            on_phase("after_seed")

        # Phase 3: measurement
        if not stop_event.is_set():
            measure_start_s = time.monotonic()
            cpu_start_s = time.process_time()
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
                for i in range(n_cw):
                    t = threading.Thread(
                        target=_churn_worker,
                        args=(master_rng.getrandbits(64), t_end),
                        name=f"dashboard-churn-{i}",
                        daemon=True,
                    )
                    t.start()
                    started_threads.append(t)
                    started_churn_workers += 1
                sched_t = threading.Thread(
                    target=_churn_scheduler,
                    args=(schedule, t_end, n_cw),
                    name="dashboard-churn-sched",
                    daemon=True,
                )
                sched_t.start()
                started_threads.append(sched_t)

            for v_idx in range(config.viewers):
                t = threading.Thread(
                    target=_viewer_loop,
                    args=(v_idx, master_rng.getrandbits(64), measure_start_s, t_end),
                    name=f"dashboard-viewer-{v_idx}",
                    daemon=True,
                )
                t.start()
                started_threads.append(t)

            _wait_until(t_end, stop_event)
            measure_end_s = min(time.monotonic(), t_end)
            cpu_end_s = time.process_time()
    except BaseException as exc:
        if isinstance(exc, KeyboardInterrupt) and interrupted_signal is None:
            interrupted_signal = int(signal.SIGINT)
        run_error = f"{type(exc).__name__}: {exc}"
        raise
    finally:
        try:
            stop_event.set()
            if measure_start_s > 0.0 and measure_end_s == 0.0:
                measure_end_s = min(time.monotonic(), t_end)
                cpu_end_s = time.process_time()
            for _ in range(started_churn_workers):
                churn_queue.put(None)
            for t in started_threads:
                t.join()
        except BaseException as exc:
            if run_error is None:
                run_error = f"{type(exc).__name__}: {exc}"
            raise
        finally:
            try:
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

                    with ThreadPoolExecutor(
                        max_workers=config.seed_concurrency,
                        thread_name_prefix="dashboard-cleanup",
                    ) as pool:
                        for ok in pool.map(_cleanup_one, remaining):
                            if not ok:
                                cleanup_errors += 1

                in_doubt = tracker.in_doubt_ids()
                if in_doubt:
                    def _resolve_in_doubt_one(req_id: str) -> bool:
                        try:
                            jid = _resolve_in_doubt_create(client, ApiError, req_id, attempts=3)
                        except Exception:
                            return False
                        needs_term = tracker.resolve_in_doubt_created(req_id, jid)
                        if not needs_term:
                            return True
                        try:
                            _terminate_with_retry(client, ApiError, jid, attempts=3)
                            tracker.record_terminated_ok(jid)
                            return True
                        except Exception:
                            return False

                    with ThreadPoolExecutor(
                        max_workers=config.seed_concurrency,
                        thread_name_prefix="dashboard-cleanup",
                    ) as pool:
                        for ok in pool.map(_resolve_in_doubt_one, in_doubt):
                            if not ok:
                                cleanup_errors += 1

                created_total, terminated_total = tracker.counts()
                still_remaining = len(tracker.unterminated_ids())
                still_in_doubt = len(tracker.in_doubt_ids())
                window_s = (
                    max(0.0, measure_end_s - measure_start_s) if measure_start_s > 0.0 else 0.0
                )
                harness_cpu_s = (
                    max(0.0, cpu_end_s - cpu_start_s) if measure_start_s > 0.0 else 0.0
                )
                signal_name: str | None = None
                if interrupted_signal is not None:
                    try:
                        signal_name = signal.Signals(interrupted_signal).name
                    except ValueError:
                        signal_name = f"SIG{interrupted_signal}"
                complete = {
                    "type": "complete",
                    "measure_start_s": measure_start_s,
                    "measure_end_s": measure_end_s,
                    "window_s": window_s,
                    "harness_cpu_s": harness_cpu_s,
                    "dropped_polls": dropped_polls,
                    "seeded_count": seeded_count,
                    "seed_retries": seed_retries,
                    "seed_failures": seed_failures,
                    "history_created": history_created,
                    "history_terminated": history_terminated,
                    "first_list_exited_entries": first_list_exited,
                    "auth_errors": auth_errors,
                    "churn_intended_events": churn_intended_events,
                    "churn_intended_rate_per_s": churn_intended_rate,
                    "churn_attempted_events": churn_attempted,
                    "churn_succeeded_events": churn_succeeded,
                    "churn_failed_events": churn_failed,
                    "churn_achieved_rate_per_s": (
                        (churn_succeeded / window_s) if window_s > 0.0 else 0.0
                    ),
                    "cleanup_created_total": created_total,
                    "cleanup_terminated_total": terminated_total,
                    "cleanup_remaining": still_remaining,
                    "cleanup_in_doubt": still_in_doubt,
                    "cleanup_all_terminated": (still_remaining == 0 and still_in_doubt == 0),
                    "cleanup_errors": cleanup_errors,
                    "interrupted": interrupted_signal is not None,
                    "signal": signal_name,
                    "error": run_error,
                }
                try:
                    writer.write(complete)
                finally:
                    try:
                        writer.close()
                    finally:
                        try:
                            client.close()
                        finally:
                            stop_event.close()
            finally:
                for sig, prev in prev_signals.items():
                    signal.signal(sig, prev)

    return complete


def _int_arg(min_val: int) -> Callable[[str], int]:
    def _parse(val: str) -> int:
        n = int(val)
        if n < min_val:
            raise argparse.ArgumentTypeError(f"must be >= {min_val}, got {val}")
        return n
    return _parse


def _float_arg(min_val: float, *, strict: bool = False) -> Callable[[str], float]:
    def _parse(val: str) -> float:
        x = float(val)
        if not math.isfinite(x) or (x <= min_val if strict else x < min_val):
            op = ">" if strict else ">="
            raise argparse.ArgumentTypeError(f"must be finite and {op} {min_val}, got {val}")
        return x
    return _parse


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description=(
            "Measure dashboard read-path load on /v1/frontend/* against a live rvisor API "
            "(URL from RVISOR_API_URL, bearer key from RVISOR_API_KEY / RVISOR_API_KEY_FILE)."
        )
    )
    p.add_argument("--out", required=True, help="Output JSONL file path.")
    p.add_argument("--resources", type=_int_arg(0), default=10, help="Live sandboxes to seed (default: 10).")
    p.add_argument("--viewers", type=_int_arg(0), default=1, help="Concurrent open-loop viewers (default: 1).")
    p.add_argument("--duration", type=_float_arg(0.0, strict=True), default=10.0, help="Measurement duration in seconds (default: 10.0).")
    p.add_argument("--interval", type=_float_arg(0.0, strict=True), default=2.0, help="Per-viewer polling interval in seconds (default: 2.0).")
    p.add_argument("--detail-per-poll", type=_int_arg(0), default=1, help="Single-sandbox detail reads per poll (default: 1).")
    p.add_argument(
        "--check-viewers",
        type=_int_arg(0),
        default=None,
        help="Parse and check list bodies on only the first C viewers; the rest time and count bytes without parsing (default: all viewers).",
    )
    p.add_argument("--event-rate", type=_float_arg(0.0), default=0.0, help="Open-loop churn events/s alternating create/terminate (default: 0.0).")
    p.add_argument("--burst-factor", type=_float_arg(0.0, strict=True), default=1.0, help="Rate multiplier during midpoint burst window (default: 1.0).")
    p.add_argument("--burst-seconds", type=_float_arg(0.0), default=0.0, help="Midpoint burst window length in seconds (default: 0.0).")
    p.add_argument("--history", type=_int_arg(0), default=0, help="Extra sandboxes created and terminated before measurement (default: 0).")
    p.add_argument("--seed", type=int, default=1, help="RNG seed (default: 1).")
    p.add_argument("--seed-concurrency", type=_int_arg(1), default=16, help="Bounded concurrency for history, seeding, and cleanup (default: 16).")
    p.add_argument("--churn-concurrency", type=_int_arg(1), default=16, help="Bounded worker threads for open-loop churn (default: 16).")
    p.add_argument("--timeout", type=_float_arg(0.0, strict=True), default=30.0, help="Per-request HTTP timeout in seconds (default: 30.0).")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.burst_factor < 1.0:
        raise SystemExit("--burst-factor must be >= 1.0")
    try:
        complete = run_load(LoadConfig(**vars(args)), install_signal_handlers=True)
    except KeyboardInterrupt:
        return 130
    except Exception as exc:
        print(f"dashboard_load error: {exc}", file=sys.stderr)
        return 1
    if complete.get("interrupted"):
        sig_name = complete.get("signal")
        if sig_name == "SIGINT":
            return 130
        if sig_name == "SIGTERM":
            return 143
        return 1
    if (
        not complete.get("cleanup_all_terminated")
        or complete.get("error") is not None
        or complete.get("auth_errors", 0) > 0
    ):
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
