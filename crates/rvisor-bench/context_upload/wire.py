"""HTTP/1.1 connection with socket-level byte counting, headers, and shared result types."""

from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
import http.client
import json
import math
import resource
import select
import socket
import ssl
import sys
import time
from typing import Any, Callable, Iterable, Iterator, Mapping
import urllib.parse

MAX_MISSING_DIGESTS = 200_000
MAX_CONTEXT_ENTRIES = 200_000
MAX_PUT_FILE_BYTES = 256 * 1024 * 1024
MAX_PUT_FILES_TOTAL_BYTES = 2 * 1024 * 1024 * 1024
MAX_PUT_FILES_COUNT = 200_000
MAX_JSON_BODY_BYTES = 64 * 1024 * 1024

PHASES: tuple[str, ...] = ("walk", "read", "hash", "compress", "send", "wait")
PHASE_SUM_TOLERANCE_S = 1e-4

_IDLE_CLOSE_ERRORS = (
    http.client.RemoteDisconnected,
    http.client.BadStatusLine,
    ConnectionResetError,
    BrokenPipeError,
    ConnectionAbortedError,
)


class WireError(RuntimeError):
    def __init__(
        self,
        message: str,
        *,
        status: int | None = None,
        body: bytes | None = None,
    ) -> None:
        super().__init__(message)
        self.status = status
        self.body = body


@dataclass(frozen=True)
class PhaseTiming:
    wall_s: float
    cpu_s: float

    def to_dict(self) -> dict[str, float]:
        return {"wall_s": self.wall_s, "cpu_s": self.cpu_s}

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> PhaseTiming:
        return cls(wall_s=float(data["wall_s"]), cpu_s=float(data["cpu_s"]))


class PhaseTimer:
    """Exclusive stopwatch splitting total wall and process CPU time across PHASES."""

    def __init__(self, initial_phase: str = "walk") -> None:
        if initial_phase not in PHASES:
            raise ValueError(f"unknown phase: {initial_phase!r}")
        self._wall: dict[str, float] = {p: 0.0 for p in PHASES}
        self._cpu: dict[str, float] = {p: 0.0 for p in PHASES}
        now_w, now_c = time.perf_counter(), time.process_time()
        self._start_w = self._last_w = now_w
        self._start_c = self._last_c = now_c
        self._current = initial_phase
        self._finished = False

    def switch(self, phase: str) -> str:
        if self._finished:
            raise RuntimeError("PhaseTimer already finished")
        if phase not in PHASES:
            raise ValueError(f"unknown phase: {phase!r}")
        prev = self._current
        if phase == prev:
            return prev
        now_w, now_c = time.perf_counter(), time.process_time()
        self._wall[prev] += now_w - self._last_w
        self._cpu[prev] += now_c - self._last_c
        self._last_w, self._last_c = now_w, now_c
        self._current = phase
        return prev

    @contextmanager
    def use(self, phase: str) -> Iterator[None]:
        prev = self.switch(phase)
        try:
            yield
        finally:
            if not self._finished:
                self.switch(prev)

    def finish(self) -> tuple[float, float, dict[str, PhaseTiming]]:
        if self._finished:
            raise RuntimeError("PhaseTimer already finished")
        now_w, now_c = time.perf_counter(), time.process_time()
        self._wall[self._current] += now_w - self._last_w
        self._cpu[self._current] += now_c - self._last_c
        self._last_w, self._last_c = now_w, now_c
        self._finished = True
        phases = {p: PhaseTiming(self._wall[p], self._cpu[p]) for p in PHASES}
        return now_w - self._start_w, now_c - self._start_c, phases


@dataclass(frozen=True)
class UploadResult:
    context_id: str
    wire_bytes_sent: int
    wire_bytes_received: int
    requests: int
    reconnects: int
    server_cpu_us: int
    server_cpu_before_us: int
    server_cpu_after_us: int
    store_put_bytes: int
    files_sent: int
    file_bytes_sent: int
    files_skipped: int
    file_bytes_skipped: int
    files_hashed: int
    total_wall_s: float
    total_cpu_s: float
    phases: dict[str, PhaseTiming]
    peak_rss_bytes: int | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "context_id": self.context_id,
            "wire_bytes_sent": self.wire_bytes_sent,
            "wire_bytes_received": self.wire_bytes_received,
            "requests": self.requests,
            "reconnects": self.reconnects,
            "server_cpu_us": self.server_cpu_us,
            "server_cpu_before_us": self.server_cpu_before_us,
            "server_cpu_after_us": self.server_cpu_after_us,
            "store_put_bytes": self.store_put_bytes,
            "files_sent": self.files_sent,
            "file_bytes_sent": self.file_bytes_sent,
            "files_skipped": self.files_skipped,
            "file_bytes_skipped": self.file_bytes_skipped,
            "files_hashed": self.files_hashed,
            "total_wall_s": self.total_wall_s,
            "total_cpu_s": self.total_cpu_s,
            "phases": {k: v.to_dict() for k, v in self.phases.items()},
            "peak_rss_bytes": self.peak_rss_bytes,
        }

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> UploadResult:
        return cls(
            context_id=str(data["context_id"]),
            wire_bytes_sent=int(data["wire_bytes_sent"]),
            wire_bytes_received=int(data["wire_bytes_received"]),
            requests=int(data["requests"]),
            reconnects=int(data["reconnects"]),
            server_cpu_us=int(data["server_cpu_us"]),
            server_cpu_before_us=int(data["server_cpu_before_us"]),
            server_cpu_after_us=int(data["server_cpu_after_us"]),
            store_put_bytes=int(data["store_put_bytes"]),
            files_sent=int(data["files_sent"]),
            file_bytes_sent=int(data["file_bytes_sent"]),
            files_skipped=int(data["files_skipped"]),
            file_bytes_skipped=int(data["file_bytes_skipped"]),
            files_hashed=int(data["files_hashed"]),
            total_wall_s=float(data["total_wall_s"]),
            total_cpu_s=float(data["total_cpu_s"]),
            phases={k: PhaseTiming.from_dict(v) for k, v in data["phases"].items()},
            peak_rss_bytes=(
                int(data["peak_rss_bytes"]) if data.get("peak_rss_bytes") is not None else None
            ),
        )


def current_peak_rss_bytes() -> int:
    maxrss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return int(maxrss) if sys.platform == "darwin" else int(maxrss) * 1024


def coalesce_chunks(chunks: Iterator[bytes], chunk_size: int) -> Iterator[bytes]:
    pending = bytearray()
    for data in chunks:
        if not data:
            continue
        if not pending and len(data) >= chunk_size:
            yield data
            continue
        pending.extend(data)
        if len(pending) >= chunk_size:
            yield bytes(pending)
            pending.clear()
    if pending:
        yield bytes(pending)


@dataclass(frozen=True)
class WireResponse:
    status: int
    headers: dict[str, str]
    body: bytes
    cpu_us: int | None
    store_put_bytes: int | None
    bytes_sent: int
    bytes_received: int

    def json(self) -> Any:
        try:
            return json.loads(self.body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise WireError(
                f"invalid JSON response (status {self.status}): {exc}",
                status=self.status,
                body=self.body,
            ) from exc


def require_upload_headers(resp: WireResponse, route: str) -> tuple[int, int]:
    if resp.cpu_us is None:
        raise WireError(f"{route} response missing x-rvisor-cpu-us header", status=resp.status)
    if resp.store_put_bytes is None:
        raise WireError(
            f"{route} response missing x-rvisor-store-put-bytes header", status=resp.status
        )
    return resp.cpu_us, resp.store_put_bytes


class _ByteCounter:
    __slots__ = ("bytes_sent", "bytes_received")

    def __init__(self) -> None:
        self.bytes_sent = 0
        self.bytes_received = 0


class _OutboundPacer:
    """Wall-clock outbound socket pacer capping wire send rate to bytes_per_s."""

    __slots__ = ("_bytes_per_s", "chunk_size", "_idle_reset_s", "active", "_next_at")

    def __init__(self, bytes_per_s: float) -> None:
        if not math.isfinite(bytes_per_s) or bytes_per_s <= 0.0:
            raise ValueError(f"bytes_per_s must be finite and > 0, got {bytes_per_s!r}")
        self._bytes_per_s = float(bytes_per_s)
        # Target ~10 ms pacing quanta, clamped to [4 KiB, 64 KiB].
        self.chunk_size = min(65536, max(4096, int(self._bytes_per_s * 0.01)))
        self._idle_reset_s = max(0.02, self.chunk_size / self._bytes_per_s)
        self.active = True
        self._next_at = 0.0

    def reset(self) -> None:
        self._next_at = 0.0

    def on_bytes_sent(self, n: int) -> None:
        if not self.active or n <= 0:
            return
        now = time.perf_counter()
        # Reset after pauses (read/hash/wait) so idle time never banks burst credit,
        # while preserving continuous-stream cadence across small OS sleep overshoots.
        if self._next_at == 0.0 or (now - self._next_at) > self._idle_reset_s:
            base = now
        else:
            base = self._next_at
        self._next_at = base + n / self._bytes_per_s
        sleep_s = self._next_at - now
        if sleep_s > 0.0:
            time.sleep(sleep_s)


class _CountingReader:
    def __init__(self, fp: Any, counter: _ByteCounter) -> None:
        self._fp = fp
        self._counter = counter

    def readline(self, size: int | None = -1) -> bytes:
        data = self._fp.readline() if size is None else self._fp.readline(size)
        self._counter.bytes_received += len(data)
        return data

    def read(self, size: int | None = -1) -> bytes:
        data = self._fp.read() if size is None else self._fp.read(size)
        self._counter.bytes_received += len(data)
        return data

    def read1(self, size: int = -1) -> bytes:
        data = self._fp.read1(size)
        self._counter.bytes_received += len(data)
        return data

    def readinto(self, buf: Any) -> int:
        n = self._fp.readinto(buf)
        if n:
            self._counter.bytes_received += n
        return n

    def readinto1(self, buf: Any) -> int:
        n = self._fp.readinto1(buf)
        if n:
            self._counter.bytes_received += n
        return n

    def __getattr__(self, name: str) -> Any:
        return getattr(self._fp, name)


class _CountingSocket:
    def __init__(
        self,
        sock: socket.socket,
        counter: _ByteCounter,
        pacer: _OutboundPacer | None = None,
    ) -> None:
        self._sock = sock
        self._counter = counter
        self._pacer = pacer

    @property
    def raw_sock(self) -> socket.socket:
        return self._sock

    def send(self, data: Any, flags: int = 0) -> int:
        if self._pacer is not None and self._pacer.active:
            view = memoryview(data).cast("B")
            if len(view) > self._pacer.chunk_size:
                view = view[: self._pacer.chunk_size]
            n = self._sock.send(view, flags)
        else:
            n = self._sock.send(data, flags)
        self._counter.bytes_sent += n
        if self._pacer is not None:
            self._pacer.on_bytes_sent(n)
        return n

    def sendall(self, data: Any, flags: int = 0) -> None:
        view = memoryview(data).cast("B")
        total = len(view)
        sent = 0
        while sent < total:
            if self._pacer is not None and self._pacer.active:
                end = min(total, sent + self._pacer.chunk_size)
                n = self._sock.send(view[sent:end], flags)
            else:
                n = self._sock.send(view[sent:], flags)
            if n == 0:
                raise BrokenPipeError("socket connection broken during sendall")
            sent += n
            self._counter.bytes_sent += n
            if self._pacer is not None:
                self._pacer.on_bytes_sent(n)

    def recv(self, bufsize: int, flags: int = 0) -> bytes:
        data = self._sock.recv(bufsize, flags)
        if not (flags & getattr(socket, "MSG_PEEK", 0)):
            self._counter.bytes_received += len(data)
        return data

    def recv_into(self, buffer: Any, nbytes: int = 0, flags: int = 0) -> int:
        n = self._sock.recv_into(buffer, nbytes, flags)
        if not (flags & getattr(socket, "MSG_PEEK", 0)):
            self._counter.bytes_received += n
        return n

    def makefile(self, mode: str = "r", buffering: int | None = None, **kwargs: Any) -> Any:
        fp = self._sock.makefile(mode, buffering, **kwargs)
        return _CountingReader(fp, self._counter) if "r" in mode else fp

    def close(self) -> None:
        self._sock.close()

    def __getattr__(self, name: str) -> Any:
        return getattr(self._sock, name)


def _wrap_socket(
    sock: socket.socket,
    counter: _ByteCounter,
    pacer: _OutboundPacer | None = None,
) -> _CountingSocket:
    try:
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    except OSError:
        pass
    return _CountingSocket(sock, counter, pacer)


class _CountingHTTPConnection(http.client.HTTPConnection):
    def __init__(
        self,
        host: str,
        port: int,
        counter: _ByteCounter,
        timeout: float,
        pacer: _OutboundPacer | None = None,
    ) -> None:
        super().__init__(host, port, timeout=timeout)
        self._counter = counter
        self._pacer = pacer

    def connect(self) -> None:
        super().connect()
        assert self.sock is not None
        self.sock = _wrap_socket(self.sock, self._counter, self._pacer)


class _CountingHTTPSConnection(http.client.HTTPSConnection):
    def __init__(
        self,
        host: str,
        port: int,
        counter: _ByteCounter,
        timeout: float,
        context: ssl.SSLContext,
        pacer: _OutboundPacer | None = None,
    ) -> None:
        super().__init__(host, port, timeout=timeout, context=context)
        self._counter = counter
        self._pacer = pacer

    def connect(self) -> None:
        super().connect()
        assert self.sock is not None
        self.sock = _wrap_socket(self.sock, self._counter, self._pacer)


def _parse_int_header(headers: Mapping[str, str], name: str) -> int | None:
    raw = headers.get(name)
    if raw is None:
        return None
    try:
        return int(raw.strip())
    except ValueError as exc:
        raise WireError(f"invalid integer header {name}: {raw!r}") from exc


class WireClient:
    """Single keep-alive HTTP/1.1 connection with exact socket byte accounting."""

    def __init__(
        self,
        base_url: str,
        timeout: float = 120.0,
        *,
        rate_limit_mbps: float | None = None,
    ) -> None:
        parsed = urllib.parse.urlsplit(base_url.strip())
        scheme = parsed.scheme.lower()
        if scheme not in ("http", "https") or not parsed.hostname:
            raise ValueError(f"unsupported server URL: {base_url!r}")
        if rate_limit_mbps is not None:
            if not math.isfinite(rate_limit_mbps) or rate_limit_mbps <= 0.0:
                raise ValueError(
                    f"rate_limit_mbps must be finite and > 0, got {rate_limit_mbps!r}"
                )
        self.base_url = base_url.rstrip("/")
        self._scheme = scheme
        self._host = parsed.hostname
        self._port = parsed.port or (443 if scheme == "https" else 80)
        self._base_path = parsed.path.rstrip("/")
        self._timeout = timeout
        self._counter = _ByteCounter()
        self._pacer = (
            _OutboundPacer(rate_limit_mbps * 1_000_000.0 / 8.0)
            if rate_limit_mbps is not None
            else None
        )
        self._conn: http.client.HTTPConnection | None = None
        self._conn_used = False
        self.requests = 0
        self.reconnects = 0
        self.last_cpu_us: int | None = None
        self.total_store_put_bytes = 0

    @property
    def bytes_sent(self) -> int:
        return self._counter.bytes_sent

    @property
    def bytes_received(self) -> int:
        return self._counter.bytes_received

    def reset_counters(self) -> None:
        self._counter.bytes_sent = 0
        self._counter.bytes_received = 0
        self.requests = 0
        self.reconnects = 0
        self.total_store_put_bytes = 0
        if self._pacer is not None:
            self._pacer.reset()

    def close(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            finally:
                self._conn = None
                self._conn_used = False

    def __enter__(self) -> WireClient:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def _new_conn(self) -> http.client.HTTPConnection:
        if self._scheme == "https":
            return _CountingHTTPSConnection(
                self._host,
                self._port,
                self._counter,
                timeout=self._timeout,
                context=ssl.create_default_context(),
                pacer=self._pacer,
            )
        return _CountingHTTPConnection(
            self._host, self._port, self._counter, timeout=self._timeout, pacer=self._pacer
        )

    def _check_idle_closed(self) -> bool:
        if self._conn is None or self._conn.sock is None or not self._conn_used:
            return False
        raw = getattr(self._conn.sock, "raw_sock", self._conn.sock)
        try:
            readable, _, _ = select.select([raw], [], [], 0.0)
            if not readable:
                return False
            return len(raw.recv(1, socket.MSG_PEEK)) == 0
        except OSError:
            return True

    def request(
        self,
        method: str,
        path: str,
        *,
        body: bytes | Iterable[bytes] | None = None,
        body_factory: Callable[[], Iterable[bytes]] | None = None,
        headers: Mapping[str, str] | None = None,
        timer: PhaseTimer | None = None,
    ) -> WireResponse:
        if body is not None and body_factory is not None:
            raise ValueError("pass either body or body_factory, not both")
        full_path = f"{self._base_path}{path}" if self._base_path else path
        req_headers = dict(headers) if headers else {}

        for attempt in range(2):
            if self._check_idle_closed():
                self.close()
                self.reconnects += 1

            was_reused = self._conn is not None and self._conn_used
            if self._conn is None:
                self._conn = self._new_conn()
                self._conn_used = False

            sent_before = self._counter.bytes_sent
            recv_before = self._counter.bytes_received
            req_body: Any = body_factory() if body_factory is not None else body

            try:
                if timer is not None:
                    with timer.use("send"):
                        self._conn.request(method, full_path, body=req_body, headers=req_headers)
                    with timer.use("wait"):
                        resp = self._conn.getresponse()
                        resp_body = resp.read()
                else:
                    self._conn.request(method, full_path, body=req_body, headers=req_headers)
                    resp = self._conn.getresponse()
                    resp_body = resp.read()
            except _IDLE_CLOSE_ERRORS as exc:
                self.close()
                if was_reused and attempt == 0:
                    self.reconnects += 1
                    continue
                raise WireError(f"{method} {path} failed: {exc}") from exc
            except (OSError, http.client.HTTPException) as exc:
                self.close()
                raise WireError(f"{method} {path} failed: {exc}") from exc
            except Exception:
                self.close()
                raise

            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
            self._conn_used = True
            if resp.will_close or resp_headers.get("connection", "").lower() == "close":
                self.close()

            cpu_us = _parse_int_header(resp_headers, "x-rvisor-cpu-us")
            store_put = _parse_int_header(resp_headers, "x-rvisor-store-put-bytes")
            self.requests += 1
            if cpu_us is not None:
                self.last_cpu_us = cpu_us
            if store_put is not None:
                self.total_store_put_bytes += store_put

            return WireResponse(
                status=resp.status,
                headers=resp_headers,
                body=resp_body,
                cpu_us=cpu_us,
                store_put_bytes=store_put,
                bytes_sent=self._counter.bytes_sent - sent_before,
                bytes_received=self._counter.bytes_received - recv_before,
            )

        raise WireError(f"{method} {path} failed after idle reconnect")

    def warm_connection(self) -> int:
        prev_active = self._pacer.active if self._pacer is not None else False
        if self._pacer is not None:
            self._pacer.active = False
        try:
            resp = self.request(
                "POST",
                "/v1/contexts/missing",
                body=b'{"digests":[]}',
                headers={"Content-Type": "application/json"},
            )
        finally:
            if self._pacer is not None:
                self._pacer.active = prev_active
        if resp.status != 200:
            raise WireError(
                f"warmup request failed with HTTP {resp.status}: {resp.body.decode('utf-8', 'replace')}",
                status=resp.status,
                body=resp.body,
            )
        if resp.cpu_us is None:
            raise WireError("warmup response missing x-rvisor-cpu-us header")
        self.reset_counters()
        return resp.cpu_us

    def get_listing(self, context_id: str) -> list[dict[str, Any]]:
        resp = self.request("GET", f"/v1/contexts/{context_id}/listing")
        if resp.status != 200:
            raise WireError(
                f"listing {context_id} failed with HTTP {resp.status}: {resp.body.decode('utf-8', 'replace')}",
                status=resp.status,
                body=resp.body,
            )
        doc = resp.json()
        entries = doc.get("entries")
        if not isinstance(entries, list):
            raise WireError(f"listing {context_id} response missing entries list")
        return entries


def probe_server_cpu_us(base_url: str, timeout: float = 30.0) -> int:
    with WireClient(base_url, timeout=timeout) as probe:
        resp = probe.request(
            "POST",
            "/v1/contexts/missing",
            body=b'{"digests":[]}',
            headers={"Content-Type": "application/json", "Connection": "close"},
        )
        if resp.status != 200:
            raise WireError(
                f"CPU probe failed with HTTP {resp.status}: {resp.body.decode('utf-8', 'replace')}",
                status=resp.status,
                body=resp.body,
            )
        if resp.cpu_us is None:
            raise WireError("CPU probe response missing x-rvisor-cpu-us header")
        return resp.cpu_us
