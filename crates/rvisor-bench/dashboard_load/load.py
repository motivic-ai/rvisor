#!/usr/bin/env python3
"""Synthetic dashboard read-path load harness for rvisor /v1/frontend/* routes."""

from __future__ import annotations

import argparse
import bisect
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
import errno
import http.client
import json
import math
import os
from pathlib import Path
import platform
import queue
import random
import re
import select
import signal
import socket
import ssl
import sys
import threading
import time
from typing import Any, Callable, Mapping, Sequence
import urllib.parse

_SEED_MAX_RETRIES = 5
_SEED_RETRY_BASE_S = 0.2
_DEFAULT_PAGE_LIMIT = 100
_MAX_ERROR_SAMPLES = 5
_MAX_ERROR_MSG_CHARS = 300
_MAX_ERROR_OBJ_KEYS = 16
_MAX_ERROR_SAMPLE_BYTES = 1024
_IN_DOUBT_MAX_ATTEMPTS = 5
_IN_DOUBT_RETRY_BASE_S = 0.05
_METRICS_WINDOW_MS = 60_000
_SENSITIVE_KEY_SUBSTRINGS = (
    "header",
    "authorization",
    "cookie",
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "x-api-key",
)
_CRED_BOUNDARY = r"(?:(?<![a-zA-Z0-9_-])|(?<=\\n)|(?<=\\r)|(?<=\\t))"
_HEADER_LINE_RE = re.compile(
    r"(?im)^[ \t]*(?:authorization|proxy-authorization|cookie|set-cookie|x-[a-z0-9-]+|host|user-agent|accept|content-type|content-length|connection|idempotency-key)[ \t]*:.*$"
)
_JSON_CRED_RE = re.compile(
    r'(?i)"([^"\\]*(?:authorization|proxy-authorization|cookie|set-cookie|x-api-key|api[_-]?key|token|secret|password)[^"\\]*)"\s*:\s*"(?:\\.|[^"\\])*"'
)
_ESCAPED_JSON_CRED_RE = re.compile(
    r'(?i)((?P<q>\\+")[^"\\]*(?:authorization|proxy-authorization|cookie|set-cookie|x-api-key|api[_-]?key|token|secret|password)[^"\\]*(?P=q))\s*:\s*(?P=q).*?(?P=q)'
)
_INLINE_CRED_HEADER_RE = re.compile(
    rf"(?i){_CRED_BOUNDARY}(?:(?:authorization|proxy-authorization)\s*:\s*(?:[a-z0-9_-]+\s+)?[^\s,;\"'\\]+|x-api-key\s*:\s*[^\s,;\"'\\]+|(?:cookie|set-cookie)\s*:\s*[^\r\n\"'\\]+)"
)
_BEARER_RE = re.compile(rf"(?i){_CRED_BOUNDARY}Bearer\s+[^\s,\"';&\\]+")
_BASIC_RE = re.compile(rf"(?i){_CRED_BOUNDARY}Basic\s+[^\s,\"';&\\]+")
_KV_CRED_RE = re.compile(
    rf"(?i){_CRED_BOUNDARY}([a-z0-9_-]*(?:token|api[_-]?key|secret|password))\s*=\s*(?!\[redacted\])[^\s&;,\"'\\)}}\]]+"
)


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


def _sanitize_text(
    text: str,
    *,
    api_key: str | None = None,
    max_chars: int = _MAX_ERROR_MSG_CHARS,
) -> str:
    cleaned = text
    if api_key:
        cleaned = cleaned.replace(api_key, "[redacted]")
    cleaned = _JSON_CRED_RE.sub(r'"\1":"[redacted]"', cleaned)
    cleaned = _ESCAPED_JSON_CRED_RE.sub(r"\1:\g<q>[redacted]\g<q>", cleaned)
    cleaned = _HEADER_LINE_RE.sub("", cleaned)
    cleaned = _INLINE_CRED_HEADER_RE.sub("[redacted]", cleaned)
    cleaned = _BEARER_RE.sub("Bearer [redacted]", cleaned)
    cleaned = _BASIC_RE.sub("Basic [redacted]", cleaned)
    cleaned = _KV_CRED_RE.sub(r"\1=[redacted]", cleaned)
    cleaned = " ".join(cleaned.splitlines()).strip()
    if len(cleaned) > max_chars:
        return cleaned[:max_chars]
    return cleaned


def _sanitize_error_obj(
    obj: Any,
    *,
    api_key: str | None = None,
    depth: int = 0,
) -> Any:
    if obj is None or isinstance(obj, (bool, int, float)):
        return obj
    if isinstance(obj, str):
        return _sanitize_text(obj, api_key=api_key)
    if depth >= 3:
        return _sanitize_text(str(obj), api_key=api_key)
    if isinstance(obj, Mapping):
        out: dict[str, Any] = {}
        for k, v in obj.items():
            ks = str(k)
            kl = ks.lower()
            if any(sub in kl for sub in _SENSITIVE_KEY_SUBSTRINGS):
                continue
            if len(out) >= _MAX_ERROR_OBJ_KEYS:
                break
            out[_sanitize_text(ks, api_key=api_key)] = _sanitize_error_obj(
                v, api_key=api_key, depth=depth + 1
            )
        return out
    if isinstance(obj, list):
        return [_sanitize_error_obj(v, api_key=api_key, depth=depth + 1) for v in obj[:10]]
    return _sanitize_text(str(obj), api_key=api_key)


def _bound_error_sample(
    sample: dict[str, Any],
    *,
    api_key: str | None = None,
) -> dict[str, Any]:
    encoded = json.dumps(sample, separators=(",", ":")).encode("utf-8")
    if len(encoded) <= _MAX_ERROR_SAMPLE_BYTES:
        return sample
    bounded = dict(sample)
    err_val = bounded.get("error")
    bounded["error"] = None
    base_len = len(json.dumps(bounded, separators=(",", ":")).encode("utf-8"))
    if err_val is not None:
        budget = _MAX_ERROR_SAMPLE_BYTES - base_len - 8
        if budget > 0:
            raw_err = (
                err_val
                if isinstance(err_val, str)
                else json.dumps(err_val, separators=(",", ":"))
            )
            bounded["error"] = _sanitize_text(raw_err, api_key=api_key, max_chars=budget)
    while len(json.dumps(bounded, separators=(",", ":")).encode("utf-8")) > _MAX_ERROR_SAMPLE_BYTES:
        if isinstance(bounded.get("error"), str) and bounded["error"]:
            bounded["error"] = bounded["error"][: max(0, len(bounded["error"]) - 32)] or None
        elif isinstance(bounded.get("message"), str) and bounded["message"]:
            bounded["message"] = bounded["message"][: max(0, len(bounded["message"]) - 32)]
        else:
            break
    return bounded


class _Sanitizer:
    """Shared sanitizer stripping the API key and credential patterns from all output strings."""

    def __init__(self, api_key: str | None = None) -> None:
        self.api_key = api_key or None

    def text(self, value: str, *, max_chars: int = _MAX_ERROR_MSG_CHARS) -> str:
        return _sanitize_text(value, api_key=self.api_key, max_chars=max_chars)

    def obj(self, value: Any) -> Any:
        return _sanitize_error_obj(value, api_key=self.api_key)

    def bound_sample(self, sample: dict[str, Any]) -> dict[str, Any]:
        return _bound_error_sample(sample, api_key=self.api_key)


def _parse_error_body(
    raw: bytes | str | None,
    *,
    sanitizer: _Sanitizer | None = None,
) -> tuple[str | None, Any, str]:
    """Extract (code, sanitized_error_obj, sanitized_message) from an HTTP error body."""
    san = sanitizer if sanitizer is not None else _Sanitizer()
    if raw is None:
        return None, None, ""
    text = raw.decode("utf-8", errors="replace") if isinstance(raw, (bytes, bytearray)) else str(raw)
    stripped = text.strip()
    if not stripped:
        return None, None, ""
    if stripped.startswith("{"):
        try:
            payload = json.loads(stripped)
        except json.JSONDecodeError:
            return None, None, san.text(stripped)
        if isinstance(payload, Mapping):
            err_val = payload.get("error")
            if isinstance(err_val, Mapping):
                raw_code = err_val.get("code")
                code = san.text(raw_code) if isinstance(raw_code, str) and raw_code else None
                raw_msg = (
                    err_val.get("message")
                    or payload.get("message")
                    or payload.get("detail")
                    or ""
                )
                return code, san.obj(err_val), san.text(str(raw_msg))
            if isinstance(err_val, str) and err_val:
                raw_msg = payload.get("message") or payload.get("detail") or ""
                clean_code = san.text(err_val)
                return clean_code, clean_code, san.text(str(raw_msg))
            raw_code = payload.get("code")
            if isinstance(raw_code, str) and raw_code:
                raw_msg = payload.get("message") or payload.get("detail") or ""
                clean_code = san.text(raw_code)
                err_obj = payload.get("error") if payload.get("error") is not None else clean_code
                return clean_code, san.obj(err_obj), san.text(str(raw_msg))
            raw_msg = payload.get("message") or payload.get("detail") or ""
            return None, san.obj(err_val), san.text(str(raw_msg))
    return None, None, san.text(stripped)


def _classify_transport_error(exc: BaseException) -> str:
    """Classify a transport exception into refused, reset, timed_out, closed_without_answer, or other."""
    chain: list[BaseException] = []
    seen: set[int] = set()
    cur: BaseException | None = exc
    while cur is not None and id(cur) not in seen and len(chain) < 6:
        seen.add(id(cur))
        chain.append(cur)
        cur = cur.__cause__ or cur.__context__

    # Check RemoteDisconnected / BadStatusLine before ConnectionResetError (RemoteDisconnected subclasses it).
    for item in chain:
        if isinstance(
            item,
            (
                http.client.RemoteDisconnected,
                http.client.BadStatusLine,
                http.client.IncompleteRead,
                EOFError,
            ),
        ):
            return "closed_without_answer"
    for item in chain:
        if isinstance(item, (TimeoutError, socket.timeout)):
            return "timed_out"
    for item in chain:
        if isinstance(item, ConnectionRefusedError) or getattr(item, "errno", None) == errno.ECONNREFUSED:
            return "refused"
    for item in chain:
        if isinstance(
            item, (ConnectionResetError, BrokenPipeError, ConnectionAbortedError)
        ) or getattr(item, "errno", None) in (errno.ECONNRESET, errno.EPIPE, errno.ECONNABORTED):
            return "reset"

    joined = " ".join(str(item).lower() for item in chain)
    if (
        "closed connection without response" in joined
        or "closed the connection before answering" in joined
        or "remotedisconnected" in joined
    ):
        return "closed_without_answer"
    if "timed out" in joined or "timeout" in joined:
        return "timed_out"
    if "connection refused" in joined:
        return "refused"
    if "connection reset" in joined or "broken pipe" in joined or "connection aborted" in joined:
        return "reset"
    return "other"


class _ErrorTracker:
    """Thread-safe error breakdown per side (viewer/churn) and per route with bounded samples."""

    def __init__(self, sanitizer: _Sanitizer | None = None) -> None:
        self._lock = threading.Lock()
        self._sanitizer = sanitizer if sanitizer is not None else _Sanitizer()
        self._sides: dict[str, dict[str, dict[str, Any]]] = {"viewer": {}, "churn": {}}

    def _route_bucket_locked(self, side: str, route: str) -> dict[str, Any]:
        side_map = self._sides.setdefault(side, {})
        bucket = side_map.get(route)
        if bucket is None:
            bucket = {
                "by_status": {},
                "by_code": {},
                "by_status_code": {},
                "by_transport": {},
                "samples": {},
            }
            side_map[route] = bucket
        return bucket

    def record_http_error(
        self,
        side: str,
        route: str,
        status: int,
        raw_body: bytes | str | None,
        second: int,
    ) -> tuple[str | None, str]:
        code, err_obj, msg = _parse_error_body(raw_body, sanitizer=self._sanitizer)
        code_key = code if code is not None else "(none)"
        sc_key = f"{status}:{code_key}"
        st_key = str(status)
        sample = self._sanitizer.bound_sample(
            {
                "second": second,
                "status": status,
                "code": code,
                "error": err_obj,
                "message": msg,
            }
        )
        with self._lock:
            b = self._route_bucket_locked(side, route)
            b["by_status"][st_key] = b["by_status"].get(st_key, 0) + 1
            b["by_code"][code_key] = b["by_code"].get(code_key, 0) + 1
            b["by_status_code"][sc_key] = b["by_status_code"].get(sc_key, 0) + 1
            samples = b["samples"].setdefault(sc_key, [])
            if len(samples) < _MAX_ERROR_SAMPLES:
                samples.append(sample)
        return code, msg

    def record_transport_error(
        self,
        side: str,
        route: str,
        kind: str,
        raw_message: str,
        second: int,
    ) -> None:
        t_key = f"transport:{kind}"
        msg = self._sanitizer.text(raw_message)
        sample = self._sanitizer.bound_sample(
            {
                "second": second,
                "status": 0,
                "code": None,
                "transport": kind,
                "error": None,
                "message": msg,
            }
        )
        with self._lock:
            b = self._route_bucket_locked(side, route)
            b["by_transport"][kind] = b["by_transport"].get(kind, 0) + 1
            samples = b["samples"].setdefault(t_key, [])
            if len(samples) < _MAX_ERROR_SAMPLES:
                samples.append(sample)

    def record_client_error(
        self,
        side: str,
        route: str,
        status: int,
        code: str,
        raw_message: str,
        second: int,
    ) -> None:
        clean_code = self._sanitizer.text(code)
        sc_key = f"{status}:{clean_code}"
        st_key = str(status)
        msg = self._sanitizer.text(raw_message)
        sample = self._sanitizer.bound_sample(
            {
                "second": second,
                "status": status,
                "code": clean_code,
                "error": clean_code,
                "message": msg,
            }
        )
        with self._lock:
            b = self._route_bucket_locked(side, route)
            b["by_status"][st_key] = b["by_status"].get(st_key, 0) + 1
            b["by_code"][clean_code] = b["by_code"].get(clean_code, 0) + 1
            b["by_status_code"][sc_key] = b["by_status_code"].get(sc_key, 0) + 1
            samples = b["samples"].setdefault(sc_key, [])
            if len(samples) < _MAX_ERROR_SAMPLES:
                samples.append(sample)

    def snapshot(self) -> dict[str, dict[str, dict[str, Any]]]:
        with self._lock:
            out: dict[str, dict[str, dict[str, Any]]] = {}
            for side, routes in self._sides.items():
                out[side] = {}
                for route, b in routes.items():
                    out[side][route] = {
                        "by_status": dict(b["by_status"]),
                        "by_code": dict(b["by_code"]),
                        "by_status_code": dict(b["by_status_code"]),
                        "by_transport": dict(b["by_transport"]),
                        "samples": {k: [dict(s) for s in v] for k, v in b["samples"].items()},
                    }
            return out


class _PagedAnomalyTracker:
    """Thread-safe counters and bounded samples for paged-list cursor/repeat/skip anomalies."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._counts: dict[str, int] = {
            "cursor_refused": 0,
            "repeated_entry": 0,
            "skipped_entry": 0,
        }
        self._samples: dict[str, list[dict[str, Any]]] = {
            "cursor_refused": [],
            "repeated_entry": [],
            "skipped_entry": [],
        }

    def record(self, kind: str, sample: dict[str, Any]) -> None:
        with self._lock:
            self._counts[kind] = self._counts.get(kind, 0) + 1
            buf = self._samples.setdefault(kind, [])
            if len(buf) < _MAX_ERROR_SAMPLES:
                buf.append(sample)

    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            return {
                "counts": dict(self._counts),
                "samples": {k: [dict(s) for s in v] for k, v in self._samples.items()},
            }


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

    def get(self, path: str) -> tuple[int, bytes, int, float, float, str | None, str | None]:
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
            return resp.status, body, wire_bytes, send_s, done_s, None, None
        except Exception as exc:
            done_s = time.monotonic()
            self.close()
            return (
                0,
                b"",
                0,
                send_s,
                done_s,
                f"{type(exc).__name__}: {exc}",
                _classify_transport_error(exc),
            )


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
        self._in_doubt: dict[str, str] = {}
        self._live_ids: list[str] = []
        self._live_pos: dict[str, int] = {}
        # job_id -> [create_done_s, term_start_s | None] for measurement-relevant ids
        self._active_windows: dict[str, list[float | None]] = {}

    def register_in_doubt(self, request_id: str, why: str = "in_flight") -> None:
        with self._lock:
            self._in_doubt[request_id] = why

    def update_in_doubt_reason(self, request_id: str, why: str) -> None:
        with self._lock:
            if request_id in self._in_doubt:
                self._in_doubt[request_id] = why

    def clear_in_doubt(self, request_id: str) -> None:
        with self._lock:
            self._in_doubt.pop(request_id, None)

    def in_doubt_ids(self) -> list[str]:
        with self._lock:
            return sorted(self._in_doubt)

    def in_doubt_reason(self, request_id: str) -> str:
        with self._lock:
            return self._in_doubt.get(request_id, "unknown")

    def record_history_created(self, job_id: str, *, request_id: str | None = None) -> None:
        with self._lock:
            if request_id is not None:
                self._in_doubt.pop(request_id, None)
            self._all_created.add(job_id)

    def record_created_live(self, job_id: str, *, request_id: str | None = None) -> float:
        with self._lock:
            done_s = time.monotonic()
            if request_id is not None:
                self._in_doubt.pop(request_id, None)
            self._all_created.add(job_id)
            if job_id not in self._live_pos:
                self._live_pos[job_id] = len(self._live_ids)
                self._live_ids.append(job_id)
            self._active_windows[job_id] = [done_s, None]
            return done_s

    def resolve_in_doubt_created(self, request_id: str, job_id: str) -> bool:
        """Move an in-doubt create to known created, returning True if it still needs termination."""
        with self._lock:
            self._in_doubt.pop(request_id, None)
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


def _parse_job_id_key(jid: str) -> tuple[int, int] | None:
    """Parse '<shard>:<seq>' into cursor.rs order_key (seq, shard)."""
    shard_s, sep, seq_s = jid.partition(":")
    if not sep:
        return None
    try:
        return int(seq_s), int(shard_s)
    except ValueError:
        return None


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


def check_paged_consistency(
    pages: Sequence[tuple[int, list[Mapping[str, Any]], str | None]],
    required_live: Sequence[str],
) -> tuple[list[tuple[str, int, int]], list[tuple[str, list[int]]], int]:
    """Check fetched pages of one poll for repeated or skipped entries.

    Returns (repeats[(job_id, first_page, repeat_page)],
             skips[(job_id, [page_a, page_b])],
             exited_count).
    """
    seen_page: dict[str, int] = {}
    seen_live: set[str] = set()
    repeats: list[tuple[str, int, int]] = []
    exited_count = 0
    non_empty_bounds: list[tuple[int, tuple[int, int], tuple[int, int]]] = []

    for page_idx, items, _next_cur in pages:
        first_k: tuple[int, int] | None = None
        last_k: tuple[int, int] | None = None
        for entry in items:
            if not isinstance(entry, Mapping):
                continue
            jid = entry.get("job_id") or entry.get("sandbox_id")
            if not isinstance(jid, str):
                continue
            if is_exited_entry(entry):
                exited_count += 1
            else:
                seen_live.add(jid)
            prev_p = seen_page.get(jid)
            if prev_p is not None:
                repeats.append((jid, prev_p, page_idx))
            else:
                seen_page[jid] = page_idx
            k = _parse_job_id_key(jid)
            if k is not None:
                if first_k is None:
                    first_k = k
                last_k = k
        if first_k is not None and last_k is not None:
            non_empty_bounds.append((page_idx, first_k, last_k))

    skips: list[tuple[str, list[int]]] = []
    if pages:
        walk_complete = pages[-1][2] is None
        for jid in required_live:
            if jid in seen_live:
                continue
            k = _parse_job_id_key(jid)
            if k is None:
                if walk_complete:
                    skips.append((jid, [pages[-1][0], -1]))
                continue
            matched_gap: list[int] | None = None
            if non_empty_bounds:
                p0_idx, p0_first, _p0_last = non_empty_bounds[0]
                if k > p0_first:
                    matched_gap = [-1, p0_idx]
                if matched_gap is None:
                    for i, (p_idx, p_first, p_last) in enumerate(non_empty_bounds):
                        if p_last < k < p_first:
                            matched_gap = [p_idx, p_idx]
                            break
                        if i + 1 < len(non_empty_bounds):
                            n_idx, n_first, _n_last = non_empty_bounds[i + 1]
                            if n_first < k < p_last:
                                matched_gap = [p_idx, n_idx]
                                break
            if matched_gap is None and walk_complete:
                matched_gap = [pages[-1][0], -1]
            if matched_gap is not None:
                skips.append((jid, matched_gap))

    return repeats, skips, exited_count


def _nearest_rank(sorted_values: Sequence[float], pct: int) -> float | None:
    n = len(sorted_values)
    if n == 0:
        return None
    rank = (pct * n + 99) // 100
    return sorted_values[min(max(rank, 1), n) - 1]


def build_per_second_series(
    measure_start_s: float,
    measure_end_s: float,
    window_s: float,
    scheduled_times: Sequence[float],
    churn_events: Sequence[tuple[str, bool, float, float]],
    viewer_events: Sequence[tuple[float, float]],
) -> list[dict[str, Any]]:
    """Build one summary record per second covering the measurement window and any drain tail."""
    if measure_start_s <= 0.0 and not churn_events and not viewer_events:
        return []
    n_secs = max(1, math.ceil(window_s)) if window_s > 0.0 else 0
    for _op, _ok, send_s, done_s in churn_events:
        n_secs = max(
            n_secs,
            max(0, int(send_s - measure_start_s)) + 1,
            max(0, int(done_s - measure_start_s)) + 1,
        )
    for done_s, _lat in viewer_events:
        n_secs = max(n_secs, max(0, int(done_s - measure_start_s)) + 1)
    if n_secs == 0:
        return []

    creates_sent = [0] * n_secs
    creates_completed = [0] * n_secs
    creates_failed = [0] * n_secs
    terminates_sent = [0] * n_secs
    terminates_completed = [0] * n_secs
    terminates_failed = [0] * n_secs
    viewer_lats: list[list[float]] = [[] for _ in range(n_secs)]

    send_times: list[float] = []
    done_times: list[float] = []
    for op, ok, send_s, done_s in churn_events:
        s_idx = max(0, int(send_s - measure_start_s))
        d_idx = max(0, int(done_s - measure_start_s))
        send_times.append(send_s)
        done_times.append(done_s)
        if op == "create":
            creates_sent[s_idx] += 1
            if ok:
                creates_completed[d_idx] += 1
            else:
                creates_failed[d_idx] += 1
        else:
            terminates_sent[s_idx] += 1
            if ok:
                terminates_completed[d_idx] += 1
            else:
                terminates_failed[d_idx] += 1

    for done_s, lat_s in viewer_events:
        d_idx = max(0, int(done_s - measure_start_s))
        viewer_lats[d_idx].append(lat_s * 1000.0)

    intended_sorted = sorted(t for t in scheduled_times if t < measure_end_s)
    send_times.sort()
    done_times.sort()

    series: list[dict[str, Any]] = []
    for sec in range(n_secs):
        t_end_sec = measure_start_s + sec + 1.0
        sent_before = bisect.bisect_left(send_times, t_end_sec)
        done_before = bisect.bisect_left(done_times, t_end_sec)
        in_flight = max(0, sent_before - done_before)
        intended_before = bisect.bisect_left(intended_sorted, min(t_end_sec, measure_end_s))
        backlog = max(0, intended_before - sent_before)
        lats = sorted(viewer_lats[sec])
        series.append(
            {
                "type": "second",
                "second": sec,
                "creates_sent": creates_sent[sec],
                "creates_completed": creates_completed[sec],
                "creates_failed": creates_failed[sec],
                "terminates_sent": terminates_sent[sec],
                "terminates_completed": terminates_completed[sec],
                "terminates_failed": terminates_failed[sec],
                "churn_in_flight": in_flight,
                "churn_backlog": backlog,
                "viewer_completed": len(lats),
                "viewer_p50_ms": _nearest_rank(lats, 50),
                "viewer_max_ms": lats[-1] if lats else None,
            }
        )
    return series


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
            # select() keeps microseconds; poll() rounds up to a millisecond and would send every tick late.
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
    burst_rate: float | None = None,
) -> tuple[list[tuple[float, bool]], float]:
    """Build open-loop event timestamps (t_s, in_burst) over [t_start, t_start+duration]."""
    if duration <= 0.0:
        return [], 0.0
    if burst_rate is None:
        if event_rate <= 0.0:
            return [], 0.0
        t_end = t_start + duration
        t_mid = t_start + duration / 2.0
        eff_burst = burst_factor if (burst_seconds > 0.0 and burst_factor > 1.0) else 1.0
        b_start = t_mid
        b_end = min(t_end, t_mid + burst_seconds) if eff_burst > 1.0 else t_mid
        burst_r = event_rate * eff_burst
    else:
        if event_rate <= 0.0 and (burst_seconds <= 0.0 or burst_rate <= 0.0):
            return [], 0.0
        t_end = t_start + duration
        t_mid = t_start + duration / 2.0
        b_start = t_mid
        b_end = min(t_end, t_mid + burst_seconds) if burst_seconds > 0.0 else t_mid
        burst_r = burst_rate if b_end > b_start else event_rate

    e1 = event_rate * (b_start - t_start)
    e2 = burst_r * (b_end - b_start)
    total_e = e1 + e2 + event_rate * (t_end - b_end)

    events: list[tuple[float, bool]] = []
    k = 0
    while (x := k + 0.5) < total_e:
        if x < e1:
            events.append((t_start + x / event_rate, False))
        elif x < e1 + e2 or event_rate <= 0.0:
            events.append((b_start + (x - e1) / burst_r, True))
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


def _extract_job_from_create_body(body: bytes) -> tuple[str, bool]:
    text = body.decode("utf-8", errors="replace").strip()
    if text.startswith("{"):
        payload = json.loads(text)
        if isinstance(payload, Mapping) and isinstance(payload.get("job_id"), str):
            return payload["job_id"], is_exited_entry(payload)
    for line in text.splitlines():
        k, sep, v = line.partition("=")
        if sep and k.strip() == "job_id" and v.strip():
            return v.strip(), False
    raise RuntimeError(f"create response missing job_id: {text[:120]!r}")


def _resolve_in_doubt_raw(
    rclient: Any,
    api_error_cls: type[Exception],
    request_id: str,
    *,
    attempts: int = _IN_DOUBT_MAX_ATTEMPTS,
    stop_event: _StopEvent | threading.Event | None = None,
    on_status: Callable[[int], None] | None = None,
) -> tuple[bool, str | None, bool | None, int, bool]:
    """Re-send an in-doubt create with the same request_id via a dedicated SDK Client.

    Returns (resolved, job_id, sandbox_existed, attempts_used, already_exited).
    HTTP 200 OK means the API deduplicated an existing sandbox (sandbox_existed=True);
    HTTP 201 Created means no sandbox existed before this attempt (sandbox_existed=False).
    """
    delay = _IN_DOUBT_RETRY_BASE_S
    used = 0
    payload = {"request_id": request_id, "mode": "create", "tier": "on-demand"}
    for idx in range(attempts):
        if stop_event is not None and stop_event.is_set():
            return False, None, None, used, False
        used = idx + 1
        try:
            # Client.create_sandbox discards the HTTP status (200 vs 201); _request preserves it
            # while sending the exact SDK headers on this client's dedicated connection.
            resp = rclient._request(
                "POST",
                "/v1/sandboxes",
                json_body=payload,
                extra_headers={"Idempotency-Key": request_id},
                idempotent=True,
            )
            if on_status is not None:
                on_status(resp.status)
            if resp.status in (200, 201):
                try:
                    jid, exited = _extract_job_from_create_body(resp.body)
                    return True, jid, (resp.status == 200), used, exited
                except Exception:
                    pass
        except api_error_cls as exc:
            status = getattr(exc, "status", 0)
            if on_status is not None and isinstance(status, int) and status > 0:
                on_status(status)
            if (
                isinstance(status, int)
                and 400 <= status < 500
                and status not in (401, 403, 408, 409, 429)
            ):
                return True, None, False, used, False
        except Exception:
            pass
        if idx + 1 < attempts:
            if stop_event is not None:
                if stop_event.wait(delay):
                    return False, None, None, used, False
            else:
                time.sleep(delay)
            delay *= 2.0
    return False, None, None, used, False


def _in_doubt_reason_for_exc(
    exc: Exception,
    api_error_cls: type[Exception],
    *,
    sanitizer: _Sanitizer | None = None,
) -> str:
    san = sanitizer if sanitizer is not None else _Sanitizer()
    if isinstance(exc, api_error_cls):
        code, _err_obj, _msg = _parse_error_body(getattr(exc, "body", None), sanitizer=san)
        if code is None and isinstance(getattr(exc, "code", None), str) and exc.code:
            code = san.text(exc.code)
        status = getattr(exc, "status", 0)
        return f"http_{status}:{code}" if code else f"http_{status}"
    return f"transport:{_classify_transport_error(exc)}"


def _make_request_record(
    viewer: int,
    poll: int,
    route: str,
    path: str,
    intended_t: float,
    res: tuple[int, bytes, int, float, float, str | None, str | None],
    *,
    primary: bool = False,
    error_code: str | None = None,
    page: int | None = None,
    sanitizer: _Sanitizer | None = None,
) -> dict[str, Any]:
    san = sanitizer if sanitizer is not None else _Sanitizer()
    status, _body, wire_bytes, send_s, done_s, error, transport_kind = res
    err = san.text(error) if error is not None else (None if 200 <= status < 300 else f"http_{status}")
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
    if error_code is not None:
        rec["error_code"] = san.text(error_code)
    if transport_kind is not None:
        rec["transport_error_kind"] = transport_kind
    if page is not None:
        rec["page"] = page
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
    metrics_per_poll: int = 0
    list_mode: str = "full"
    page_limit: int = _DEFAULT_PAGE_LIMIT
    pages_per_poll: int = 1
    check_viewers: int | None = None
    event_rate: float = 0.0
    burst_factor: float = 1.0
    burst_rate: float | None = None
    burst_seconds: float = 0.0
    history: int = 0
    seed: int = 1
    seed_concurrency: int = 16
    churn_concurrency: int = 16
    timeout: float = 30.0
    resolve_in_doubt: bool = False
    calibrate: bool = False
    calibrate_start: float = 50.0
    calibrate_step: float = 50.0
    calibrate_seconds: float = 5.0


def format_calibrate_summary(complete: Mapping[str, Any]) -> str:
    """Format human-readable stdout summary for a --calibrate run."""
    cal = complete.get("calibrate")
    if not isinstance(cal, Mapping):
        return "calibrate: no calibration summary"
    last_held = float(cal.get("last_held_rate_per_s", 0.0))
    intended = cal.get("last_held_intended_rate_per_s")
    if isinstance(intended, (int, float)):
        lines = [f"calibrate: last_held_rate={last_held:.2f}/s (intended={float(intended):.2f}/s)"]
    else:
        lines = [f"calibrate: last_held_rate={last_held:.2f}/s"]
    failing = cal.get("failing_step")
    if isinstance(failing, Mapping):
        lines.append(
            "failing_step: "
            f"step={failing.get('step')} "
            f"rate={float(failing.get('intended_rate_per_s', 0.0)):.2f}/s "
            f"reason={failing.get('reason')} "
            f"(achieved={float(failing.get('achieved_rate_per_s', 0.0)):.2f}/s, "
            f"succeeded={failing.get('succeeded')}, failed={failing.get('failed')})"
        )
        series = failing.get("series")
        if isinstance(series, list) and series:
            lines.append("failing_step per-second series:")
            lines.append(
                f"{'sec':>3}  {'c_sent':>6}  {'c_ok':>6}  {'c_fail':>6}  "
                f"{'t_sent':>6}  {'t_ok':>6}  {'t_fail':>6}  {'in_flt':>6}  {'backlog':>7}"
            )
            for row in series:
                lines.append(
                    f"{int(row['second']):>3}  "
                    f"{int(row['creates_sent']):>6}  {int(row['creates_completed']):>6}  {int(row['creates_failed']):>6}  "
                    f"{int(row['terminates_sent']):>6}  {int(row['terminates_completed']):>6}  {int(row['terminates_failed']):>6}  "
                    f"{int(row['churn_in_flight']):>6}  {int(row['churn_backlog']):>7}"
                )
    else:
        lines.append("failing_step: none (interrupted)")
    return "\n".join(lines)


def run_load(
    config: LoadConfig,
    *,
    api_url: str | None = None,
    api_key: str | None = None,
    on_phase: Callable[[str], None] | None = None,
    install_signal_handlers: bool = False,
) -> dict[str, Any]:
    if config.list_mode not in ("full", "paged"):
        raise ValueError(f"unsupported list_mode: {config.list_mode!r}")
    if config.burst_rate is not None and config.burst_factor != 1.0:
        raise ValueError("cannot specify both burst_factor and burst_rate")
    if config.burst_factor < 1.0:
        raise ValueError("burst_factor must be >= 1.0")

    Client, generate_request_id, resolve_api_url, resolve_api_key, ApiError, TransportError = (
        _import_rvisor()
    )
    resolved_url = resolve_api_url(api_url)
    if urllib.parse.urlsplit(resolved_url).scheme.lower() not in ("http", "https"):
        raise ValueError(f"dashboard load requires an http(s) API URL, got {resolved_url!r}")
    resolved_key = resolve_api_key(api_key)
    sanitizer = _Sanitizer(resolved_key)

    client = Client(
        url=resolved_url,
        api_key=resolved_key,
        timeout=config.timeout,
        pool_size=max(16, config.seed_concurrency, config.churn_concurrency),
        keep_alive=True,
    )
    writer = _JsonlWriter(config.out)
    tracker = LifecycleTracker()
    error_tracker = _ErrorTracker(sanitizer)
    paged_anomalies = _PagedAnomalyTracker()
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
    metrics_skip_lock = threading.Lock()
    metrics_skipped = False
    metrics_seen_ok = False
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
    scheduled_times: list[float] = []
    churn_events_lock = threading.Lock()
    churn_events: list[tuple[str, bool, float, float]] = []
    viewer_events_lock = threading.Lock()
    viewer_events: list[tuple[float, float]] = []

    in_doubt_stats_lock = threading.Lock()
    in_doubt_total = 0
    in_doubt_resolved_during_run = 0
    in_doubt_queue: queue.Queue[tuple[str, str] | None] = queue.Queue()
    resolver_thread: threading.Thread | None = None

    started_threads: list[threading.Thread] = []
    started_churn_workers = 0
    churn_queue: queue.Queue[tuple[int, str, float, bool] | None] = queue.Queue()
    calibrate_summary: dict[str, Any] | None = None
    run_error: str | None = None

    def _run_second(ts_s: float) -> int:
        if measure_start_s <= 0.0:
            return 0
        return max(0, int(ts_s - measure_start_s))

    def _note_status(status: int) -> None:
        nonlocal auth_errors
        if status == 401:
            with auth_err_lock:
                auth_errors += 1

    def _record_viewer_res(
        route: str,
        res: tuple[int, bytes, int, float, float, str | None, str | None],
    ) -> str | None:
        status, body, _wire_bytes, _send_s, done_s, err_str, transport_kind = res
        _note_status(status)
        with viewer_events_lock:
            viewer_events.append((done_s, done_s - _send_s))
        if transport_kind is not None:
            error_tracker.record_transport_error(
                "viewer", route, transport_kind, err_str or transport_kind, _run_second(done_s)
            )
            return None
        if not (200 <= status < 300):
            code, _msg = error_tracker.record_http_error(
                "viewer", route, status, body, _run_second(done_s)
            )
            return code
        return None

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
                tracker.register_in_doubt(req_id, why="seed")
                registered = True
            try:
                return req_id, client.create_sandbox(request_id=req_id).job_id
            except Exception as exc:
                if isinstance(exc, ApiError):
                    _note_status(exc.status)
                tracker.update_in_doubt_reason(
                    req_id, _in_doubt_reason_for_exc(exc, ApiError, sanitizer=sanitizer)
                )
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

    def _resolver_loop() -> None:
        nonlocal in_doubt_resolved_during_run
        rclient = Client(
            url=resolved_url,
            api_key=resolved_key,
            timeout=config.timeout,
            pool_size=1,
            keep_alive=True,
        )
        try:
            while True:
                item = in_doubt_queue.get()
                if item is None:
                    return
                if stop_event.is_set():
                    # Leave remaining in-doubt creates for the end-of-run cleanup backstop.
                    continue
                req_id, why = item
                resolved, jid, existed, attempts_used, already_exited = _resolve_in_doubt_raw(
                    rclient,
                    ApiError,
                    req_id,
                    attempts=_IN_DOUBT_MAX_ATTEMPTS,
                    stop_event=stop_event,
                    on_status=_note_status,
                )
                if not resolved:
                    continue
                if jid is not None:
                    if already_exited:
                        tracker.record_history_created(jid, request_id=req_id)
                        tracker.record_terminated_ok(jid)
                    else:
                        tracker.record_created_live(jid, request_id=req_id)
                else:
                    tracker.clear_in_doubt(req_id)
                with in_doubt_stats_lock:
                    in_doubt_resolved_during_run += 1
                writer.write(
                    {
                        "type": "in_doubt_resolved",
                        "request_id": req_id,
                        "job_id": jid,
                        "why": why,
                        "attempts": attempts_used,
                        "sandbox_existed": existed,
                        "resolved_by": "background",
                        "second": _run_second(time.monotonic()),
                    }
                )
        finally:
            rclient.close()

    def _start_resolver() -> None:
        nonlocal resolver_thread
        if resolver_thread is not None:
            return
        rt = threading.Thread(
            target=_resolver_loop,
            name="dashboard-in-doubt-resolver",
            daemon=True,
        )
        rt.start()
        resolver_thread = rt

    def _viewer_loop(viewer_idx: int, viewer_seed: int, t_start: float, window_end: float) -> None:
        nonlocal workers_skipped, metrics_skipped, metrics_seen_ok, dropped_polls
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

                # Phase A: sandboxes list (full or paged); defer error parsing/locking to Phase E.
                paged_results: list[
                    tuple[
                        int,
                        str,
                        tuple[int, bytes, int, float, float, str | None, str | None],
                        list[Mapping[str, Any]] | None,
                        str | None,
                        str | None,
                    ]
                ] = []
                l_res: tuple[int, bytes, int, float, float, str | None, str | None] | None = None

                if config.list_mode == "full":
                    l_res = vclient.get("/v1/frontend/sandboxes")
                else:
                    next_cur: str | None = None
                    for page_idx in range(config.pages_per_poll):
                        if page_idx > 0 and stop_event.is_set():
                            break
                        if page_idx == 0:
                            ppath = f"/v1/frontend/sandboxes?limit={config.page_limit}"
                        else:
                            assert next_cur is not None
                            ppath = (
                                f"/v1/frontend/sandboxes?limit={config.page_limit}"
                                f"&cursor={urllib.parse.quote(next_cur, safe='')}"
                            )
                        p_res = vclient.get(ppath)
                        p_status, p_body, _p_bytes, _p_send, _p_done, p_err, _p_tk = p_res

                        parsed_items: list[Mapping[str, Any]] | None = None
                        parsed_next: str | None = None
                        parse_err: str | None = None

                        need_eager_parse = config.pages_per_poll > 1
                        if need_eager_parse and p_status == 200 and p_err is None:
                            try:
                                payload = json.loads(p_body.decode("utf-8"))
                                items = payload.get("sandboxes")
                                if isinstance(items, list):
                                    parsed_items = items
                                    raw_next = payload.get("next_cursor")
                                    parsed_next = raw_next if isinstance(raw_next, str) and raw_next else None
                                else:
                                    parse_err = "missing sandboxes list"
                            except Exception as exc:
                                parse_err = sanitizer.text(f"decode_error: {exc}")

                        paged_results.append(
                            (page_idx, ppath, p_res, parsed_items, parsed_next, parse_err)
                        )
                        if p_status != 200 or p_err is not None or parse_err is not None or parsed_next is None:
                            break
                        next_cur = parsed_next

                # Phase B: workers_list
                if not stop_event.is_set():
                    with workers_skip_lock:
                        skip_workers = workers_skipped
                    if not skip_workers:
                        w_res = vclient.get("/v1/frontend/workers")
                        w_err_code = _record_viewer_res("workers_list", w_res)
                        writer.write(
                            _make_request_record(
                                viewer_idx,
                                poll_idx,
                                "workers_list",
                                "/v1/frontend/workers",
                                intended_t,
                                w_res,
                                error_code=w_err_code,
                                sanitizer=sanitizer,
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

                # Phase C: detail reads
                for _ in range(config.detail_per_poll):
                    if stop_event.is_set():
                        break
                    jid = tracker.pick_live_id(rng)
                    if jid is None:
                        break
                    dpath = f"/v1/frontend/sandboxes/{jid}"
                    d_res = vclient.get(dpath)
                    d_err_code = _record_viewer_res("sandbox_detail", d_res)
                    writer.write(
                        _make_request_record(
                            viewer_idx,
                            poll_idx,
                            "sandbox_detail",
                            dpath,
                            intended_t,
                            d_res,
                            error_code=d_err_code,
                            sanitizer=sanitizer,
                        )
                    )

                # Phase D: metrics reads (default 0 -> untouched RNG and zero requests)
                for _ in range(config.metrics_per_poll):
                    if stop_event.is_set():
                        break
                    with metrics_skip_lock:
                        skip_metrics = metrics_skipped
                    if skip_metrics:
                        break
                    jid = tracker.pick_live_id(rng)
                    if jid is None:
                        break
                    t1_ms = int(time.time() * 1000)
                    t0_ms = max(0, t1_ms - _METRICS_WINDOW_MS)
                    mpath = f"/v1/frontend/sandboxes/{jid}/metrics?t0={t0_ms}&t1={t1_ms}"
                    m_res = vclient.get(mpath)
                    m_err_code = _record_viewer_res("sandbox_metrics", m_res)
                    writer.write(
                        _make_request_record(
                            viewer_idx,
                            poll_idx,
                            "sandbox_metrics",
                            mpath,
                            intended_t,
                            m_res,
                            error_code=m_err_code,
                            sanitizer=sanitizer,
                        )
                    )
                    if 200 <= m_res[0] < 300:
                        with metrics_skip_lock:
                            metrics_seen_ok = True
                    elif m_res[0] in (404, 405):
                        should_log_skip = False
                        should_break = False
                        with metrics_skip_lock:
                            if m_res[0] == 405 or not metrics_seen_ok:
                                should_break = True
                                if not metrics_skipped:
                                    metrics_skipped = True
                                    should_log_skip = True
                        if should_log_skip:
                            writer.write(
                                {
                                    "type": "route_skip",
                                    "route": "sandbox_metrics",
                                    "status": m_res[0],
                                    "reason": "metrics route not available",
                                    "time_s": m_res[4],
                                }
                            )
                        if should_break:
                            break

                # Phase E: parse/check list body after all dependent HTTP requests
                if config.list_mode == "full":
                    assert l_res is not None
                    l_err_code = _record_viewer_res("sandboxes_list", l_res)
                    l_status, l_body, _l_bytes, l_send, l_done, l_err, _l_tk = l_res
                    list_rec = _make_request_record(
                        viewer_idx,
                        poll_idx,
                        "sandboxes_list",
                        "/v1/frontend/sandboxes",
                        intended_t,
                        l_res,
                        primary=True,
                        error_code=l_err_code,
                        sanitizer=sanitizer,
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
                                error_tracker.record_client_error(
                                    "viewer",
                                    "sandboxes_list",
                                    l_status,
                                    "missing_sandboxes_list",
                                    "missing sandboxes list",
                                    _run_second(l_done),
                                )
                        except Exception as exc:
                            clean_dec = sanitizer.text(f"decode_error: {exc}")
                            list_rec["error"] = clean_dec
                            error_tracker.record_client_error(
                                "viewer",
                                "sandboxes_list",
                                l_status,
                                "decode_error",
                                clean_dec,
                                _run_second(l_done),
                            )
                    writer.write(list_rec)
                else:
                    checked_pages: list[tuple[int, list[Mapping[str, Any]], str | None]] = []
                    page_recs: list[dict[str, Any]] = []
                    all_ok = True
                    for page_idx, ppath, p_res, p_items, p_next, p_parse_err in paged_results:
                        p_err_code = _record_viewer_res("sandboxes_list", p_res)
                        p_status, p_body, _p_bytes, p_send, p_done, p_err, _p_tk = p_res
                        is_cursor_refused = p_err is None and (
                            p_err_code in ("invalid_cursor", "cursor_unavailable")
                            or (page_idx > 0 and p_status in (400, 410))
                        )
                        if is_cursor_refused:
                            _c, _eo, ref_msg = _parse_error_body(p_body, sanitizer=sanitizer)
                            paged_anomalies.record(
                                "cursor_refused",
                                {
                                    "viewer": viewer_idx,
                                    "poll": poll_idx,
                                    "page": page_idx,
                                    "second": _run_second(p_done),
                                    "status": p_status,
                                    "code": p_err_code,
                                    "message": ref_msg,
                                },
                            )
                            writer.write(
                                {
                                    "type": "violation",
                                    "job_id": None,
                                    "kind": "cursor_refused",
                                    "count": 1,
                                    "viewer": viewer_idx,
                                    "poll": poll_idx,
                                    "page": page_idx,
                                    "intended_send_s": intended_t,
                                    "actual_send_s": p_send,
                                    "done_s": p_done,
                                }
                            )
                        prec = _make_request_record(
                            viewer_idx,
                            poll_idx,
                            "sandboxes_list",
                            ppath,
                            intended_t,
                            p_res,
                            primary=(page_idx == 0),
                            error_code=p_err_code,
                            page=page_idx,
                            sanitizer=sanitizer,
                        )
                        prec["checked"] = False
                        if p_status == 200 and p_err is None:
                            if p_items is None and p_parse_err is None and want_check:
                                try:
                                    payload = json.loads(p_body.decode("utf-8"))
                                    raw_items = payload.get("sandboxes")
                                    if isinstance(raw_items, list):
                                        p_items = raw_items
                                        raw_next = payload.get("next_cursor")
                                        p_next = raw_next if isinstance(raw_next, str) and raw_next else None
                                    else:
                                        p_parse_err = "missing sandboxes list"
                                except Exception as exc:
                                    p_parse_err = sanitizer.text(f"decode_error: {exc}")
                            if p_parse_err is not None:
                                prec["error"] = p_parse_err
                                all_ok = False
                                code_lbl = (
                                    "missing_sandboxes_list"
                                    if p_parse_err == "missing sandboxes list"
                                    else "decode_error"
                                )
                                error_tracker.record_client_error(
                                    "viewer",
                                    "sandboxes_list",
                                    p_status,
                                    code_lbl,
                                    p_parse_err,
                                    _run_second(p_done),
                                )
                            elif want_check and p_items is not None:
                                prec["checked"] = True
                                prec["sandbox_count"] = len(p_items)
                                checked_pages.append((page_idx, p_items, p_next))
                        else:
                            all_ok = False
                        page_recs.append(prec)

                    if want_check and all_ok and checked_pages:
                        first_send = paged_results[0][2][3]
                        last_done = paged_results[-1][2][4]
                        required = tracker.required_live_ids(first_send, last_done)
                        repeats, skips, exited_count = check_paged_consistency(checked_pages, required)
                        page_recs[0]["exited_count"] = exited_count
                        _record_first_exited(exited_count)
                        for jid, first_p, rep_p in repeats:
                            paged_anomalies.record(
                                "repeated_entry",
                                {
                                    "viewer": viewer_idx,
                                    "poll": poll_idx,
                                    "job_id": jid,
                                    "first_page": first_p,
                                    "repeat_page": rep_p,
                                    "second": _run_second(last_done),
                                },
                            )
                            writer.write(
                                {
                                    "type": "violation",
                                    "job_id": jid,
                                    "kind": "duplicate",
                                    "count": 2,
                                    "viewer": viewer_idx,
                                    "poll": poll_idx,
                                    "first_page": first_p,
                                    "repeat_page": rep_p,
                                    "intended_send_s": intended_t,
                                    "actual_send_s": first_send,
                                    "done_s": last_done,
                                }
                            )
                        for jid, gap in skips:
                            paged_anomalies.record(
                                "skipped_entry",
                                {
                                    "viewer": viewer_idx,
                                    "poll": poll_idx,
                                    "job_id": jid,
                                    "between_pages": gap,
                                    "second": _run_second(last_done),
                                },
                            )
                            writer.write(
                                {
                                    "type": "violation",
                                    "job_id": jid,
                                    "kind": "skipped",
                                    "count": 0,
                                    "viewer": viewer_idx,
                                    "poll": poll_idx,
                                    "between_pages": gap,
                                    "intended_send_s": intended_t,
                                    "actual_send_s": first_send,
                                    "done_s": last_done,
                                }
                            )

                    for prec in page_recs:
                        writer.write(prec)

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

    def _run_churn_op(
        rng: random.Random,
        seq: int,
        op: str,
        intended_t: float,
        in_burst: bool,
        *,
        step_idx: int | None = None,
        step_events: list[tuple[str, bool, float, float]] | None = None,
        step_lock: threading.Lock | None = None,
    ) -> tuple[bool, str, float, float]:
        nonlocal churn_attempted, churn_succeeded, churn_failed, in_doubt_total
        actual_send_s = time.monotonic()
        done_s: float | None = None
        job_id: str | None = None
        ok = False
        err_msg: str | None = None
        err_status: int | None = None
        err_code: str | None = None
        err_transport: str | None = None
        actual_op = op
        try:
            picked = None
            if op == "terminate":
                picked, actual_send_s = tracker.claim_live_for_terminate(rng)
            if picked is not None:
                job_id = picked
                try:
                    client.terminate_sandbox(job_id)
                finally:
                    done_s = time.monotonic()
                tracker.record_terminated_ok(job_id)
            else:
                actual_op = "create"
                req_id = generate_request_id()
                tracker.register_in_doubt(req_id, why="in_flight")
                actual_send_s = time.monotonic()
                try:
                    info = client.create_sandbox(request_id=req_id)
                    done_s = time.monotonic()
                    job_id = info.job_id
                except Exception as exc:
                    done_s = time.monotonic()
                    if _is_definitive_create_rejection(exc, ApiError):
                        tracker.clear_in_doubt(req_id)
                    else:
                        why = _in_doubt_reason_for_exc(exc, ApiError, sanitizer=sanitizer)
                        tracker.update_in_doubt_reason(req_id, why)
                        with in_doubt_stats_lock:
                            in_doubt_total += 1
                        if config.resolve_in_doubt:
                            in_doubt_queue.put((req_id, why))
                    raise
                tracker.record_created_live(job_id, request_id=req_id)
            ok = True
        except Exception as exc:
            if done_s is None:
                done_s = time.monotonic()
            sec = _run_second(done_s)
            if isinstance(exc, ApiError):
                _note_status(exc.status)
                err_status = exc.status
                raw_body = getattr(exc, "body", None)
                err_code, _m = error_tracker.record_http_error(
                    "churn", actual_op, exc.status, raw_body, sec
                )
            else:
                err_status = 0
                err_transport = _classify_transport_error(exc)
                error_tracker.record_transport_error(
                    "churn", actual_op, err_transport, f"{type(exc).__name__}: {exc}", sec
                )
            err_msg = sanitizer.text(f"{type(exc).__name__}: {exc}")
        assert done_s is not None
        with churn_stats_lock:
            churn_attempted += 1
            churn_succeeded += int(ok)
            churn_failed += int(not ok)
        if step_events is not None and step_lock is not None:
            with step_lock:
                step_events.append((actual_op, ok, actual_send_s, done_s))
        else:
            with churn_events_lock:
                churn_events.append((actual_op, ok, actual_send_s, done_s))
        rec: dict[str, Any] = {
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
        if err_status is not None:
            rec["status"] = err_status
        if err_code is not None:
            rec["error_code"] = err_code
        if err_transport is not None:
            rec["transport_error_kind"] = err_transport
        if step_idx is not None:
            rec["calibrate_step"] = step_idx
        writer.write(rec)
        return ok, actual_op, actual_send_s, done_s

    def _churn_worker(worker_seed: int, window_end: float) -> None:
        rng = random.Random(worker_seed)
        while True:
            item = churn_queue.get()
            if item is None:
                return
            seq, op, intended_t, in_burst = item
            if stop_event.is_set() or time.monotonic() >= window_end:
                continue
            _run_churn_op(rng, seq, op, intended_t, in_burst)

    def _churn_scheduler(
        schedule: list[tuple[float, bool]],
        window_end: float,
        n_workers: int,
        target_queue: queue.Queue[tuple[int, str, float, bool] | None] | None = None,
    ) -> None:
        q = churn_queue if target_queue is None else target_queue
        try:
            for seq, (intended_t, in_burst) in enumerate(schedule):
                if stop_event.is_set() or time.monotonic() >= window_end:
                    break
                if not _wait_until(intended_t, stop_event) or time.monotonic() >= window_end:
                    break
                q.put((seq, "create" if (seq % 2 == 0) else "terminate", intended_t, in_burst))
        finally:
            for _ in range(n_workers):
                q.put(None)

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

        # Phase 3: measurement or calibration
        if not stop_event.is_set():
            if config.calibrate:
                measure_start_s = time.monotonic()
                cpu_start_s = time.process_time()
                if on_phase is not None:
                    on_phase("before_measure")
                if config.resolve_in_doubt:
                    _start_resolver()

                step_idx = 0
                last_held_rate = 0.0
                last_held_intended_rate = 0.0
                failing_step: dict[str, Any] | None = None
                n_cw = max(1, config.churn_concurrency)

                while not stop_event.is_set():
                    rate = config.calibrate_start + step_idx * config.calibrate_step
                    step_q: queue.Queue[tuple[int, str, float, bool] | None] = queue.Queue()
                    step_events: list[tuple[str, bool, float, float]] = []
                    step_lock = threading.Lock()
                    step_threads: list[threading.Thread] = []
                    threads_ready = threading.Barrier(n_cw + 2)
                    sched_go = threading.Event()
                    step_end_box = [math.inf]
                    step_sched_box: list[tuple[list[tuple[float, bool]], float]] = []

                    def _step_worker(w_seed: int, s_idx: int) -> None:
                        rng_w = random.Random(w_seed)
                        try:
                            threads_ready.wait()
                        except threading.BrokenBarrierError:
                            return
                        while True:
                            it = step_q.get()
                            if it is None:
                                return
                            sq, op_s, it_t, ib = it
                            if stop_event.is_set() or time.monotonic() >= step_end_box[0]:
                                continue
                            _run_churn_op(
                                rng_w,
                                sq,
                                op_s,
                                it_t,
                                ib,
                                step_idx=s_idx,
                                step_events=step_events,
                                step_lock=step_lock,
                            )

                    def _step_sched_runner() -> None:
                        try:
                            threads_ready.wait()
                        except threading.BrokenBarrierError:
                            for _ in range(n_cw):
                                step_q.put(None)
                            return
                        sched_go.wait()
                        if not step_sched_box or stop_event.is_set():
                            for _ in range(n_cw):
                                step_q.put(None)
                            return
                        s_sched, s_end = step_sched_box[0]
                        _churn_scheduler(s_sched, s_end, n_cw, step_q)

                    step_start = 0.0
                    step_end = 0.0
                    step_sched: list[tuple[float, bool]] = []
                    try:
                        for i in range(n_cw):
                            t = threading.Thread(
                                target=_step_worker,
                                args=(master_rng.getrandbits(64), step_idx),
                                name=f"dashboard-churn-{i}",
                                daemon=True,
                            )
                            t.start()
                            step_threads.append(t)
                        st_sched = threading.Thread(
                            target=_step_sched_runner,
                            name="dashboard-churn-sched",
                            daemon=True,
                        )
                        st_sched.start()
                        step_threads.append(st_sched)
                        threads_ready.wait()
                        step_start = time.monotonic()
                        step_end = step_start + config.calibrate_seconds
                        step_end_box[0] = step_end
                        step_sched, _step_int_rate = compute_churn_schedule(
                            step_start,
                            config.calibrate_seconds,
                            rate,
                            1.0,
                            0.0,
                        )
                        churn_intended_events += len(step_sched)
                        step_sched_box.append((step_sched, step_end))
                        sched_go.set()
                        _wait_until(step_end, stop_event)
                    finally:
                        threads_ready.abort()
                        sched_go.set()
                        for _ in range(n_cw):
                            step_q.put(None)
                        for t in step_threads:
                            t.join()

                    step_actual_end = min(time.monotonic(), step_end)
                    step_window_s = (
                        config.calibrate_seconds
                        if step_actual_end >= step_end
                        else max(0.0, step_actual_end - step_start)
                    )
                    step_ok = sum(
                        1
                        for _o, ok_s, _s, d_s in step_events
                        if ok_s and step_start <= d_s <= step_actual_end
                    )
                    step_fail = sum(1 for _o, ok_s, _s, _d in step_events if not ok_s)
                    step_achieved = (step_ok / step_window_s) if step_window_s > 0.0 else 0.0
                    step_series = build_per_second_series(
                        step_start,
                        step_actual_end,
                        step_window_s,
                        [t for t, _ in step_sched],
                        step_events,
                        [],
                    )

                    if stop_event.is_set():
                        break

                    low_rate = step_achieved < 0.90 * rate
                    had_fail = step_fail > 0
                    if had_fail and low_rate:
                        reason: str | None = "write_failed_and_achieved_below_90pct"
                    elif had_fail:
                        reason = "write_failed"
                    elif low_rate:
                        reason = "achieved_below_90pct"
                    else:
                        reason = None

                    step_rec = {
                        "type": "calibrate_step",
                        "step": step_idx,
                        "intended_rate_per_s": rate,
                        "intended_events": len(step_sched),
                        "achieved_rate_per_s": step_achieved,
                        "succeeded": step_ok,
                        "failed": step_fail,
                        "window_s": step_window_s,
                        "passed": reason is None,
                        "reason": reason,
                        "series": step_series,
                    }
                    writer.write(step_rec)
                    if reason is None:
                        last_held_rate = min(rate, step_achieved)
                        last_held_intended_rate = rate
                        step_idx += 1
                    else:
                        failing_step = step_rec
                        break

                measure_end_s = time.monotonic()
                t_end = measure_end_s
                cpu_end_s = time.process_time()
                churn_intended_rate = (
                    (churn_intended_events / max(1e-9, measure_end_s - measure_start_s))
                    if measure_end_s > measure_start_s
                    else 0.0
                )
                calibrate_summary = {
                    "last_held_rate_per_s": last_held_rate,
                    "last_held_intended_rate_per_s": last_held_intended_rate,
                    "steps_passed": step_idx,
                    "failing_step": failing_step,
                }
            else:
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
                    burst_rate=config.burst_rate,
                )
                churn_intended_events = len(schedule)
                scheduled_times = [t for t, _ in schedule]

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
                    if config.resolve_in_doubt:
                        _start_resolver()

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
        run_error = sanitizer.text(f"{type(exc).__name__}: {exc}")
        raise
    finally:
        try:
            stop_event.set()
            if measure_start_s > 0.0 and measure_end_s == 0.0:
                measure_end_s = min(time.monotonic(), t_end) if t_end > 0.0 else time.monotonic()
                cpu_end_s = time.process_time()
            for _ in range(started_churn_workers):
                churn_queue.put(None)
            try:
                for t in started_threads:
                    t.join()
            finally:
                if resolver_thread is not None:
                    in_doubt_queue.put(None)
                    resolver_thread.join()
        except BaseException as exc:
            if run_error is None:
                run_error = sanitizer.text(f"{type(exc).__name__}: {exc}")
            raise
        finally:
            try:
                window_s = (
                    max(0.0, measure_end_s - measure_start_s) if measure_start_s > 0.0 else 0.0
                )
                if measure_start_s > 0.0 and not config.calibrate:
                    series = build_per_second_series(
                        measure_start_s,
                        measure_end_s,
                        window_s,
                        scheduled_times,
                        churn_events,
                        viewer_events,
                    )
                    for sec_rec in series:
                        writer.write(sec_rec)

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
                cleanup_resolved_in_doubt = 0
                if in_doubt:
                    cleanup_res_lock = threading.Lock()

                    def _resolve_in_doubt_one(req_id: str) -> bool:
                        nonlocal cleanup_resolved_in_doubt
                        why = tracker.in_doubt_reason(req_id)
                        rclient = Client(
                            url=resolved_url,
                            api_key=resolved_key,
                            timeout=config.timeout,
                            pool_size=1,
                            keep_alive=True,
                        )
                        try:
                            resolved, jid, existed, attempts_used, already_exited = (
                                _resolve_in_doubt_raw(
                                    rclient,
                                    ApiError,
                                    req_id,
                                    attempts=3,
                                    stop_event=None,
                                    on_status=_note_status,
                                )
                            )
                        finally:
                            rclient.close()
                        if not resolved:
                            return False
                        with cleanup_res_lock:
                            cleanup_resolved_in_doubt += 1
                        writer.write(
                            {
                                "type": "in_doubt_resolved",
                                "request_id": req_id,
                                "job_id": jid,
                                "why": why,
                                "attempts": attempts_used,
                                "sandbox_existed": existed,
                                "resolved_by": "cleanup",
                                "second": None,
                            }
                        )
                        if jid is None:
                            tracker.clear_in_doubt(req_id)
                            return True
                        if already_exited:
                            tracker.record_history_created(jid, request_id=req_id)
                            tracker.record_terminated_ok(jid)
                            return True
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
                harness_cpu_s = (
                    max(0.0, cpu_end_s - cpu_start_s) if measure_start_s > 0.0 else 0.0
                )
                signal_name: str | None = None
                if interrupted_signal is not None:
                    try:
                        signal_name = signal.Signals(interrupted_signal).name
                    except ValueError:
                        signal_name = f"SIG{interrupted_signal}"
                complete: dict[str, Any] = {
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
                    "in_doubt_total": in_doubt_total,
                    "in_doubt_resolved_during_run": in_doubt_resolved_during_run,
                    "cleanup_resolved_in_doubt": cleanup_resolved_in_doubt,
                    "error_breakdown": error_tracker.snapshot(),
                    "cleanup_created_total": created_total,
                    "cleanup_terminated_total": terminated_total,
                    "cleanup_remaining": still_remaining,
                    "cleanup_in_doubt": still_in_doubt,
                    "cleanup_all_terminated": (still_remaining == 0 and still_in_doubt == 0),
                    "cleanup_errors": cleanup_errors,
                }
                if config.list_mode == "paged":
                    complete["paged_anomalies"] = paged_anomalies.snapshot()
                if calibrate_summary is not None:
                    complete["calibrate"] = calibrate_summary
                # Keep auth_errors, cleanup_all_terminated, interrupted, signal, error in order for grid.sh's is_finished check.
                complete["interrupted"] = interrupted_signal is not None
                complete["signal"] = signal_name
                complete["error"] = run_error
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
    p.add_argument("--metrics-per-poll", type=_int_arg(0), default=0, help="Single-sandbox metrics reads per poll (default: 0).")
    p.add_argument(
        "--list-mode",
        choices=("full", "paged"),
        default="full",
        help="Sandbox list mode: full (unpaginated) or paged (cursor pagination) (default: full).",
    )
    p.add_argument(
        "--page-limit",
        type=_int_arg(1),
        default=_DEFAULT_PAGE_LIMIT,
        help=f"Page size in paged list mode (default: {_DEFAULT_PAGE_LIMIT}).",
    )
    p.add_argument(
        "--pages-per-poll",
        type=_int_arg(1),
        default=1,
        help="Maximum pages to follow per poll in paged list mode (default: 1).",
    )
    p.add_argument(
        "--check-viewers",
        type=_int_arg(0),
        default=None,
        help="Parse and check list bodies on only the first C viewers; the rest time and count bytes without parsing (default: all viewers).",
    )
    p.add_argument("--event-rate", type=_float_arg(0.0), default=0.0, help="Open-loop churn events/s alternating create/terminate (default: 0.0).")
    burst_grp = p.add_mutually_exclusive_group()
    burst_grp.add_argument(
        "--burst-factor",
        type=_float_arg(0.0, strict=True),
        default=None,
        help="Rate multiplier during midpoint burst window (default: 1.0; exclusive with --burst-rate).",
    )
    burst_grp.add_argument(
        "--burst-rate",
        type=_float_arg(0.0, strict=True),
        default=None,
        help="Absolute churn events/s during midpoint burst window (exclusive with --burst-factor).",
    )
    p.add_argument("--burst-seconds", type=_float_arg(0.0), default=0.0, help="Midpoint burst window length in seconds (default: 0.0).")
    p.add_argument("--history", type=_int_arg(0), default=0, help="Extra sandboxes created and terminated before measurement (default: 0).")
    p.add_argument("--seed", type=int, default=1, help="RNG seed (default: 1).")
    p.add_argument("--seed-concurrency", type=_int_arg(1), default=16, help="Bounded concurrency for history, seeding, and cleanup (default: 16).")
    p.add_argument("--churn-concurrency", type=_int_arg(1), default=16, help="Bounded worker threads for open-loop churn (default: 16).")
    p.add_argument("--timeout", type=_float_arg(0.0, strict=True), default=30.0, help="Per-request HTTP timeout in seconds (default: 30.0).")
    p.add_argument("--resolve-in-doubt", action="store_true", help="Resolve in-doubt churn creates off the timing path during the run (default: resolve at cleanup only).")
    p.add_argument("--calibrate", action="store_true", help="Ramp churn rate in steps with no viewers to find the sustainable rate.")
    p.add_argument("--calibrate-start", type=_float_arg(0.0, strict=True), default=50.0, help="Initial churn rate in events/s for --calibrate (default: 50.0).")
    p.add_argument("--calibrate-step", type=_float_arg(0.0, strict=True), default=50.0, help="Churn rate increment in events/s per step for --calibrate (default: 50.0).")
    p.add_argument("--calibrate-seconds", type=_float_arg(0.0, strict=True), default=5.0, help="Duration in seconds per step for --calibrate (default: 5.0).")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.burst_factor is not None and args.burst_factor < 1.0:
        raise SystemExit("--burst-factor must be >= 1.0")
    cfg_kwargs = vars(args).copy()
    if cfg_kwargs["burst_factor"] is None:
        cfg_kwargs["burst_factor"] = 1.0
    try:
        complete = run_load(LoadConfig(**cfg_kwargs), install_signal_handlers=True)
    except KeyboardInterrupt:
        return 130
    except Exception as exc:
        print(f"dashboard_load error: {exc}", file=sys.stderr)
        return 1
    if args.calibrate:
        print(format_calibrate_summary(complete))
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
