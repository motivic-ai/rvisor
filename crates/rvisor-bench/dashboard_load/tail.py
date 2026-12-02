#!/usr/bin/env python3
"""Open-loop reader for `GET /v1/sandboxes/<id>/output` that feeds `ChatterChecker`."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import errno
import http.client
import json
import math
import os
from pathlib import Path
import re
import signal
import socket
import ssl
import sys
import threading
import time
from typing import Any, Callable, Mapping
import urllib.parse

try:
    from chatter_check import ChatterChecker
except ModuleNotFoundError:
    _THIS_DIR = str(Path(__file__).resolve().parent)
    if _THIS_DIR not in sys.path:
        sys.path.insert(0, _THIS_DIR)
    from chatter_check import ChatterChecker
from report import nearest_rank

MAX_SAMPLES_PER_KIND = 5
_U64_MAX = 0xFFFF_FFFF_FFFF_FFFF
_U16_MAX = 0xFFFF
_EPS = 1e-9

ENV_API_URL_KEYS = (
    "RVISOR_API_URL",
    "RVISOR_GATEWAY_URL",
    "RVISOR_PLATFORM_GATEWAY_URL",
)
ENV_API_KEY = "RVISOR_API_KEY"
ENV_API_KEY_FILE = "RVISOR_API_KEY_FILE"

_JOB_ID_RE = re.compile(r"^[0-9]+:[0-9]+$")
_ERROR_CODE_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$")


def validate_job_id(job_id: str) -> str:
    trimmed = job_id.strip()
    if not _JOB_ID_RE.match(trimmed):
        raise ValueError(f"invalid job_id {job_id!r} (expected '<shard>:<sequence>')")
    shard_s, seq_s = trimmed.split(":", 1)
    shard = int(shard_s)
    seq = int(seq_s)
    if shard > _U16_MAX or seq > _U64_MAX:
        raise ValueError(f"job_id out of range: {job_id!r}")
    return f"{shard}:{seq}"


def resolve_api_url(url: str | None = None, env: Mapping[str, str] | None = None) -> str:
    raw = url.strip() if url is not None and url.strip() else ""
    if not raw:
        source = os.environ if env is None else env
        for key in ENV_API_URL_KEYS:
            val = source.get(key, "").strip()
            if val:
                raw = val
                break
    if not raw:
        raise ValueError("rvisor API URL is not configured; set RVISOR_API_URL or pass --url")
    if any(ord(ch) <= 0x20 or ord(ch) == 0x7F for ch in raw):
        raise ValueError("API URL must not contain spaces or control characters")
    # No message here repeats the URL or the parser's own text: either can hold a credential.
    try:
        parsed = urllib.parse.urlsplit(raw)
        port = parsed.port
    except ValueError:
        raise ValueError("invalid API URL: expected http://host[:port] or https://host[:port]") from None
    if parsed.username is not None or parsed.password is not None:
        raise ValueError("API URL must not carry credentials")
    if parsed.scheme.lower() not in ("http", "https") or not parsed.hostname:
        raise ValueError("unsupported HTTP API URL: expected http://host[:port] or https://host[:port]")
    if port == 0 or parsed.query or parsed.fragment:
        raise ValueError("API URL must not carry port 0, a query or a fragment")
    return raw


def resolve_api_key(
    api_key: str | None = None,
    env: Mapping[str, str] | None = None,
) -> str | None:
    if api_key is not None:
        key: str | None = api_key.strip() or None
    else:
        source = os.environ if env is None else env
        val = source.get(ENV_API_KEY, "").strip()
        if val:
            key = val
        else:
            path = source.get(ENV_API_KEY_FILE, "").strip()
            if not path:
                return None
            try:
                with open(path, "r", encoding="utf-8") as fh:
                    key = fh.read().strip()
            except OSError as exc:
                raise ValueError(f"cannot read API key file: {exc.strerror or type(exc).__name__}") from exc
            if not key or any(ch.isspace() for ch in key):
                raise ValueError("API key file must hold one key without whitespace")
    if key is not None and any(ch in key for ch in ("\r", "\n", "\x00")):
        raise ValueError("API key contains illegal control characters")
    return key


def _filter_message(raw: str, secret: str | None = None, limit: int = 200) -> str:
    text = raw
    if secret:
        text = text.replace(secret, "<redacted>")
    cleaned = "".join(ch if 0x20 <= ord(ch) <= 0x7E else " " for ch in text)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > limit:
        return collapsed[: limit - 3] + "..."
    return collapsed


def _parse_kv_lines(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    for line in text.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            k = k.strip()
            if k:
                out[k] = v.strip()
    return out


def format_http_error(
    status: int,
    reason: str,
    body: bytes,
    secret: str | None = None,
) -> tuple[str, str]:
    kind = f"http_{status}"
    raw_text = body[:4096].decode("utf-8", errors="replace").strip()
    raw_code: str | None = None
    raw_msg: str | None = None

    if raw_text.startswith("{"):
        try:
            payload = json.loads(raw_text)
        except json.JSONDecodeError:
            payload = None
        if isinstance(payload, dict):
            if isinstance(payload.get("error"), str):
                raw_code = payload["error"]
            elif isinstance(payload.get("code"), str):
                raw_code = payload["code"]
            if isinstance(payload.get("message"), str):
                raw_msg = payload["message"]
            elif isinstance(payload.get("detail"), str):
                raw_msg = payload["detail"]
    elif "=" in raw_text:
        kv = _parse_kv_lines(raw_text)
        raw_code = kv.get("error")
        raw_msg = kv.get("message")

    code: str | None = None
    if (
        isinstance(raw_code, str)
        and _ERROR_CODE_RE.match(raw_code)
        and not (secret and secret in raw_code)
    ):
        code = raw_code

    msg = _filter_message(raw_msg if raw_msg else reason, secret=secret)
    text = f"HTTP {status}"
    if code:
        text += f" ({code})"
    if msg:
        text += f": {msg}"
    return kind, text


def format_transport_error(exc: BaseException) -> tuple[str, str]:
    if isinstance(exc, (TimeoutError, socket.timeout)):
        kind = "timeout"
    elif isinstance(exc, ConnectionRefusedError):
        kind = "connection_refused"
    elif isinstance(
        exc,
        (
            http.client.RemoteDisconnected,
            http.client.BadStatusLine,
            http.client.IncompleteRead,
            ConnectionResetError,
            BrokenPipeError,
            ConnectionAbortedError,
            EOFError,
        ),
    ):
        kind = "connection_closed"
    elif isinstance(exc, http.client.HTTPException):
        kind = "http_error"
    elif isinstance(exc, OSError):
        kind = "os_error"
    else:
        kind = "transport_error"

    # The exception's own text can quote the host or the path, so none of it is kept.
    detail = ""
    if isinstance(exc, ssl.SSLError):
        detail = getattr(exc, "reason", None) or ""
    elif isinstance(exc, OSError) and exc.errno is not None:
        detail = errno.errorcode.get(exc.errno, str(exc.errno))
    name = type(exc).__name__
    return kind, f"{name}: {detail}" if re.fullmatch(r"[A-Za-z0-9_]+", detail) else name


def _parse_u64_header(raw: str | None) -> int | None:
    if raw is None:
        return None
    s = raw.strip()
    if not (s and s.isascii() and s.isdigit()):
        return None
    val = int(s)
    return val if 0 <= val <= _U64_MAX else None


class _NoDelayMixin:
    def connect(self) -> None:
        super().connect()  # type: ignore[misc]
        sock = getattr(self, "sock", None)
        if sock is not None:
            try:
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass


class _NoDelayHTTPConnection(_NoDelayMixin, http.client.HTTPConnection):
    pass


class _NoDelayHTTPSConnection(_NoDelayMixin, http.client.HTTPSConnection):
    pass


@dataclass(frozen=True)
class OutputReadResult:
    status: int
    reason: str
    body: bytes
    headers: Mapping[str, str]
    actual_send_s: float
    done_s: float
    received_unix_ms: int
    error_kind: str | None = None
    error_text: str | None = None


class _OutputConnection:
    """Single HTTP/1.1 keep-alive connection; never retries silently."""

    def __init__(self, base_url: str, api_key: str | None, timeout: float) -> None:
        parsed = urllib.parse.urlsplit(base_url)
        self._scheme = parsed.scheme.lower()
        assert parsed.hostname is not None
        self._host = parsed.hostname
        self._port = parsed.port or (443 if self._scheme == "https" else 80)
        self._base_path = parsed.path.rstrip("/")
        self._timeout = timeout
        self._secret = api_key
        self._headers: dict[str, str] = {
            "Accept": "application/octet-stream",
            "Connection": "keep-alive",
        }
        if api_key:
            self._headers["Authorization"] = f"Bearer {api_key}"
        self._conn: http.client.HTTPConnection | None = None

    def _ensure_conn(self) -> http.client.HTTPConnection:
        if self._conn is None:
            if self._scheme == "https":
                self._conn = _NoDelayHTTPSConnection(
                    self._host,
                    self._port,
                    timeout=self._timeout,
                    context=ssl.create_default_context(),
                )
            else:
                self._conn = _NoDelayHTTPConnection(
                    self._host,
                    self._port,
                    timeout=self._timeout,
                )
        return self._conn

    def close(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            except Exception:
                pass
            self._conn = None

    def get(
        self,
        path: str,
        *,
        clock: Callable[[], float],
        wall_clock_ms: Callable[[], int],
    ) -> OutputReadResult:
        full_path = f"{self._base_path}{path}"
        send_s = clock()
        try:
            conn = self._ensure_conn()
            conn.request("GET", full_path, headers=self._headers)
            resp = conn.getresponse()
            body = resp.read()
            done_s = clock()
            received_unix_ms = wall_clock_ms()
            headers = {k.lower(): v for k, v in resp.getheaders()}
            status = resp.status
            reason = resp.reason or ""
            if resp.will_close:
                self.close()
        except Exception as exc:
            self.close()
            done_s = clock()
            received_unix_ms = wall_clock_ms()
            kind, text = format_transport_error(exc)
            return OutputReadResult(
                status=0,
                reason="",
                body=b"",
                headers={},
                actual_send_s=send_s,
                done_s=done_s,
                received_unix_ms=received_unix_ms,
                error_kind=kind,
                error_text=text,
            )

        if status != 200:
            kind, text = format_http_error(status, reason, body, secret=self._secret)
            return OutputReadResult(
                status=status,
                reason=reason,
                body=b"",
                headers=headers,
                actual_send_s=send_s,
                done_s=done_s,
                received_unix_ms=received_unix_ms,
                error_kind=kind,
                error_text=text,
            )

        return OutputReadResult(
            status=status,
            reason=reason,
            body=body,
            headers=headers,
            actual_send_s=send_s,
            done_s=done_s,
            received_unix_ms=received_unix_ms,
        )


def _default_wall_clock_ms() -> int:
    return time.time_ns() // 1_000_000


class OutputTailer:
    """Open-loop tailer for `GET /v1/sandboxes/<id>/output` feeding `ChatterChecker`."""

    def __init__(
        self,
        job_id: str,
        *,
        url: str | None = None,
        api_key: str | None = None,
        env: Mapping[str, str] | None = None,
        duration: float = 10.0,
        interval: float = 0.5,
        from_offset: int | None = None,
        stall_after: float | None = None,
        stall_for: float | None = None,
        timeout: float = 10.0,
        on_record: Callable[[dict[str, Any]], None] | None = None,
        clock: Callable[[], float] | None = None,
        wall_clock_ms: Callable[[], int] | None = None,
        sleep_fn: Callable[[float], bool] | None = None,
        stop_event: threading.Event | None = None,
    ) -> None:
        self.job_id = validate_job_id(job_id)
        if not math.isfinite(duration) or duration <= 0.0:
            raise ValueError(f"duration must be finite and > 0, got {duration}")
        if not math.isfinite(interval) or interval <= 0.0:
            raise ValueError(f"interval must be finite and > 0, got {interval}")
        if not math.isfinite(timeout) or timeout <= 0.0:
            raise ValueError(f"timeout must be finite and > 0, got {timeout}")
        if from_offset is not None:
            if isinstance(from_offset, bool) or not isinstance(from_offset, int) or from_offset < 0 or from_offset > _U64_MAX:
                raise ValueError(f"from_offset must be an integer in 0..2^64-1, got {from_offset!r}")
        if (stall_after is None) != (stall_for is None):
            raise ValueError("--stall-after and --stall-for must be set together")
        if stall_after is not None and (not math.isfinite(stall_after) or stall_after < 0.0):
            raise ValueError(f"stall_after must be finite and >= 0, got {stall_after}")
        if stall_for is not None and (not math.isfinite(stall_for) or stall_for <= 0.0):
            raise ValueError(f"stall_for must be finite and > 0, got {stall_for}")

        resolved_url = resolve_api_url(url, env=env)
        resolved_key = resolve_api_key(api_key, env=env)

        self.duration = duration
        self.interval = interval
        self.from_offset = from_offset
        self.stall_after = stall_after
        self.stall_for = stall_for
        self.next_offset = 0 if from_offset is None else from_offset
        self.checker = ChatterChecker(start_offset=0 if from_offset is None else None)

        self._conn = _OutputConnection(resolved_url, resolved_key, timeout)
        self._on_record = on_record
        self._clock = time.monotonic if clock is None else clock
        self._wall_clock_ms = _default_wall_clock_ms if wall_clock_ms is None else wall_clock_ms
        self._sleep_fn = sleep_fn
        self._stop_event = threading.Event() if stop_event is None else stop_event

        self.polls_sent = 0
        self.polls_skipped = 0
        self.polls_late = 0
        self._failed_by_kind: dict[str, int] = {}
        self.total_bytes = 0
        self.gaps_told_count = 0
        self.gaps_told_bytes = 0
        self._route_violation_counts: dict[str, int] = {}
        self._route_violation_samples: dict[str, list[dict[str, Any]]] = {}
        self._actual_latencies_ms: list[float] = []

    def close(self) -> None:
        self._conn.close()

    def _emit(self, record: dict[str, Any]) -> None:
        if self._on_record is not None:
            self._on_record(record)

    def _record_route_violation(self, kind: str, **detail: Any) -> None:
        self._route_violation_counts[kind] = self._route_violation_counts.get(kind, 0) + 1
        samples = self._route_violation_samples.setdefault(kind, [])
        if len(samples) < MAX_SAMPLES_PER_KIND:
            samples.append(detail)

    def _build_output_path(self, offset: int) -> str:
        return f"/v1/sandboxes/{self.job_id}/output?offset={offset}"

    def _wait_until(self, target_s: float) -> bool:
        while not self._stop_event.is_set():
            rem = target_s - self._clock()
            if rem <= 0.0:
                return True
            if self._sleep_fn is not None:
                if self._sleep_fn(rem):
                    return False
            else:
                self._stop_event.wait(rem)
        return False

    def _should_skip_for_stall(self, rel_intended: float, now_rel: float) -> bool:
        if self.stall_after is None or self.stall_for is None:
            return False
        stall_start = self.stall_after - _EPS
        stall_end = self.stall_after + self.stall_for - _EPS
        if stall_start <= rel_intended < stall_end:
            return True
        return rel_intended < stall_start and stall_start <= now_rel < stall_end

    def _handle_response(
        self,
        poll_idx: int,
        intended_s: float,
        asked: int,
        late: bool,
        lateness_s: float,
        res: OutputReadResult,
    ) -> dict[str, Any]:
        actual_latency_s = max(0.0, res.done_s - res.actual_send_s)
        intended_latency_s = max(0.0, res.done_s - intended_s)
        self.polls_sent += 1
        if late:
            self.polls_late += 1
        self._actual_latencies_ms.append(actual_latency_s * 1000.0)

        served: int | None = None
        next_hdr: int | None = None
        nbytes = 0

        if res.error_kind is not None:
            self._failed_by_kind[res.error_kind] = self._failed_by_kind.get(res.error_kind, 0) + 1
        else:
            raw_served = res.headers.get("x-rvisor-output-offset")
            raw_next = res.headers.get("x-rvisor-output-next")
            served = _parse_u64_header(raw_served)
            next_hdr = _parse_u64_header(raw_next)
            nbytes = len(res.body)
            shown = {
                "offset": None if raw_served is None else _filter_message(raw_served, self._conn._secret, 64),
                "next": None if raw_next is None else _filter_message(raw_next, self._conn._secret, 64),
            }

            if served is None:
                # Without the offset the bytes cannot be placed: they are dropped and asked for again.
                nbytes = 0
                self._record_route_violation(
                    "invalid_offset_header",
                    poll=poll_idx,
                    asked=asked,
                    value=shown["offset"],
                )
                if next_hdr is None:
                    self._record_route_violation(
                        "invalid_next_header",
                        poll=poll_idx,
                        asked=asked,
                        value=shown["next"],
                    )
            else:
                self.total_bytes += nbytes
                if served > asked:
                    self.gaps_told_count += 1
                    self.gaps_told_bytes += served - asked
                    self.checker.gap(asked, served)
                elif served < asked:
                    self._record_route_violation(
                        "served_before_asked",
                        poll=poll_idx,
                        asked=asked,
                        served=served,
                        bytes=nbytes,
                        next=next_hdr,
                    )

                self.checker.feed(served, res.body, res.received_unix_ms)

                expected_next = served + nbytes
                if next_hdr is None:
                    self._record_route_violation(
                        "invalid_next_header",
                        poll=poll_idx,
                        asked=asked,
                        served=served,
                        bytes=nbytes,
                        expected_next=expected_next,
                        value=shown["next"],
                    )
                elif next_hdr != expected_next:
                    self._record_route_violation(
                        "next_mismatch",
                        poll=poll_idx,
                        asked=asked,
                        served=served,
                        bytes=nbytes,
                        expected_next=expected_next,
                        next=next_hdr,
                    )
                # The reader continues from what it has fed, whatever the header says.
                self.next_offset = expected_next

        record: dict[str, Any] = {
            "type": "read",
            "poll": poll_idx,
            "intended_send_s": intended_s,
            "actual_send_s": res.actual_send_s,
            "done_s": res.done_s,
            "lateness_s": lateness_s,
            "late": late,
            "actual_latency_s": actual_latency_s,
            "intended_latency_s": intended_latency_s,
            "offset_asked": asked,
            "offset_served": served,
            "bytes": nbytes,
            "offset_next": next_hdr,
            "status": res.status,
            "error_kind": res.error_kind,
            "error": res.error_text,
        }
        return record

    def complete_record(self) -> dict[str, Any]:
        sorted_ms = sorted(self._actual_latencies_ms)
        route_violations = {
            kind: {
                "count": self._route_violation_counts[kind],
                "samples": list(self._route_violation_samples[kind]),
            }
            for kind in sorted(self._route_violation_counts)
        }
        route_violations_total = sum(self._route_violation_counts.values())
        checker_summary = self.checker.summary()
        return {
            "type": "complete",
            "ok": bool(checker_summary["ok"] and route_violations_total == 0),
            "interrupted": self._stop_event.is_set(),
            "polls_sent": self.polls_sent,
            "polls_skipped": self.polls_skipped,
            "polls_late": self.polls_late,
            "failed_by_kind": {k: self._failed_by_kind[k] for k in sorted(self._failed_by_kind)},
            "bytes": self.total_bytes,
            "gaps_told": {
                "count": self.gaps_told_count,
                "bytes": self.gaps_told_bytes,
            },
            "route_violations_total": route_violations_total,
            "route_violations": route_violations,
            "read_latency_ms": {
                "count": len(sorted_ms),
                "p50": nearest_rank(sorted_ms, 50),
                "p99": nearest_rank(sorted_ms, 99),
                "max": sorted_ms[-1] if sorted_ms else None,
            },
            "checker": checker_summary,
        }

    def run(self, on_record: Callable[[dict[str, Any]], None] | None = None) -> dict[str, Any]:
        if on_record is not None:
            self._on_record = on_record
        t_start = self._clock()
        t_end = t_start + self.duration
        poll_idx = 0
        try:
            while not self._stop_event.is_set():
                rel_intended = poll_idx * self.interval
                if rel_intended >= self.duration - _EPS:
                    break
                intended_s = t_start + rel_intended

                pre_wait_s = t_start if poll_idx == 0 else self._clock()
                if self._should_skip_for_stall(rel_intended, pre_wait_s - t_start):
                    self.polls_skipped += 1
                    poll_idx += 1
                    continue

                if poll_idx > 0 and pre_wait_s >= t_end - _EPS:
                    break
                if pre_wait_s < intended_s:
                    if not self._wait_until(intended_s):
                        break
                    if self._clock() >= t_end - _EPS:
                        break

                asked = self.next_offset
                res = self._conn.get(
                    self._build_output_path(asked),
                    clock=self._clock,
                    wall_clock_ms=self._wall_clock_ms,
                )
                lateness_s = max(0.0, res.actual_send_s - intended_s)
                late = (pre_wait_s > intended_s + _EPS) or (lateness_s >= self.interval - _EPS)
                rec = self._handle_response(
                    poll_idx,
                    intended_s,
                    asked,
                    late,
                    lateness_s,
                    res,
                )
                self._emit(rec)
                poll_idx += 1
        finally:
            self.close()

        # The route gives no end marker or total length today, so the tail cannot be checked.
        self.checker.finish(complete=False)
        complete = self.complete_record()
        self._emit(complete)
        return complete


def _int_arg(min_val: int, max_val: int = _U64_MAX) -> Callable[[str], int]:
    def _parse(val: str) -> int:
        if not (val.isascii() and val.isdigit()):
            raise argparse.ArgumentTypeError(f"expected integer in {min_val}..{max_val}, got {val!r}")
        n = int(val)
        if n < min_val or n > max_val:
            raise argparse.ArgumentTypeError(f"must be in {min_val}..{max_val}, got {val!r}")
        return n

    return _parse


def _float_arg(min_val: float, *, strict: bool = False) -> Callable[[str], float]:
    def _parse(val: str) -> float:
        try:
            x = float(val)
        except ValueError as exc:
            raise argparse.ArgumentTypeError(f"invalid float {val!r}") from exc
        if not math.isfinite(x) or (x <= min_val if strict else x < min_val):
            op = ">" if strict else ">="
            raise argparse.ArgumentTypeError(f"must be finite and {op} {min_val}, got {val!r}")
        return x

    return _parse


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description=(
            "Open-loop reader for GET /v1/sandboxes/<id>/output feeding ChatterChecker "
            "(URL from RVISOR_API_URL, bearer key from RVISOR_API_KEY / RVISOR_API_KEY_FILE)."
        )
    )
    p.add_argument("job_id", help="Sandbox job ID (<shard>:<sequence>).")
    p.add_argument(
        "--duration",
        type=_float_arg(0.0, strict=True),
        default=10.0,
        help="Tail duration in seconds (default: 10.0).",
    )
    p.add_argument(
        "--interval",
        type=_float_arg(0.0, strict=True),
        default=0.5,
        help="Open-loop polling interval in seconds (default: 0.5).",
    )
    p.add_argument(
        "--from-offset",
        type=_int_arg(0),
        default=None,
        help="Attach mid-stream starting from byte offset N (passes start_offset=None to ChatterChecker).",
    )
    p.add_argument(
        "--stall-after",
        type=_float_arg(0.0),
        default=None,
        help="Stop reading once, S seconds into the run (requires --stall-for).",
    )
    p.add_argument(
        "--stall-for",
        type=_float_arg(0.0, strict=True),
        default=None,
        help="Duration T in seconds to stop reading (requires --stall-after).",
    )
    p.add_argument(
        "--timeout",
        type=_float_arg(0.0, strict=True),
        default=10.0,
        help="Per-request HTTP timeout in seconds (default: 10.0).",
    )
    p.add_argument(
        "--out",
        default=None,
        help="Output JSONL file path (default: stdout).",
    )
    p.add_argument(
        "--url",
        default=None,
        help="API base URL override (default: RVISOR_API_URL).",
    )
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if (args.stall_after is None) != (args.stall_for is None):
        parser.error("--stall-after and --stall-for must be used together")

    stop_event = threading.Event()
    stopped_by: list[int] = []
    prev_signals: dict[int, Any] = {}
    if threading.current_thread() is threading.main_thread():
        def _handle_stop(signum: int, _frame: Any) -> None:
            stopped_by.append(signum)
            stop_event.set()

        for sig in (signal.SIGINT, signal.SIGTERM):
            prev_signals[sig] = signal.getsignal(sig)
            signal.signal(sig, _handle_stop)

    out_fh = None
    try:
        try:
            tailer = OutputTailer(
                args.job_id,
                url=args.url,
                duration=args.duration,
                interval=args.interval,
                from_offset=args.from_offset,
                stall_after=args.stall_after,
                stall_for=args.stall_for,
                timeout=args.timeout,
                stop_event=stop_event,
            )
        except ValueError as exc:
            print(f"tail error: {exc}", file=sys.stderr)
            return 2

        if args.out is not None and args.out != "-":
            out_fh = open(args.out, "w", encoding="utf-8")
            sink = out_fh
        else:
            sink = sys.stdout

        def _write_record(rec: dict[str, Any]) -> None:
            sink.write(json.dumps(rec, separators=(",", ":")) + "\n")

        complete = tailer.run(on_record=_write_record)
        sink.flush()
    finally:
        if out_fh is not None:
            out_fh.close()
        for sig, prev in prev_signals.items():
            signal.signal(sig, prev)

    if stopped_by and complete["interrupted"]:
        return 128 + stopped_by[0]
    return 0 if complete["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
