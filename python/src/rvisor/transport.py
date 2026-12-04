"""Thread-safe zero-dependency HTTP/1.1 keep-alive transport for the rvisor Python SDK.

Design chosen by measurement (`python/benchmarks/transport_bench.py`, recorded in
`python/BENCHMARKS.md`):
- Uses stdlib `http.client.HTTPConnection` (and lazy-imported `ssl` +
  `HTTPSConnection` only for `https://` URLs so HTTP import latency stays minimal).
- Pools idle connections in a bounded LIFO `list` protected by a `threading.Lock`,
  with `TCP_NODELAY` enabled on connect.
- Stale keep-alive socket recovery:
  - For idempotent requests (`GET`/`HEAD`/`PUT`/`DELETE`/`OPTIONS`, requests with
    `Idempotency-Key`, or `idempotent=True`): zero-syscall fast path with a single
    automatic retry on a **fresh** TCP connection if sending or reading the status
    line fails on a reused idle socket (`RemoteDisconnected`, `CannotSendRequest`,
    `ConnectionResetError`, `BrokenPipeError`, `ConnectionAbortedError`). Once
    `getresponse()` succeeds, body reads are never retried.
  - For non-idempotent requests (e.g., `POST /exec`, `POST /snapshot`): probes
    `select.select([sock], [], [], 0)` before acquiring a pooled socket to evict
    already-closed sockets up front and never retries after writing the request.
"""

from __future__ import annotations

from dataclasses import dataclass
import http.client
import math
import select
import socket
import threading
import urllib.parse
from typing import Iterator, Mapping

from .errors import ConfigurationError, TransportError
from .types import BINARY_VERSION_TAG, X_RVISOR_BINARY_VERSION_HEADER


_MAX_POOL_SIZE = 16
_IDEMPOTENT_METHODS = frozenset({"GET", "HEAD", "PUT", "DELETE", "OPTIONS"})
_ILLEGAL_CTRL = frozenset({"\r", "\n", "\x00"})


def _validate_timeout(value: float, label: str = "timeout") -> float:
    if isinstance(value, bool):
        raise ConfigurationError(f"{label} must be a positive finite number")
    try:
        out = float(value)
    except (TypeError, ValueError) as exc:
        raise ConfigurationError(f"invalid {label}: {value!r}") from exc
    if not math.isfinite(out) or out <= 0.0:
        raise ConfigurationError(f"{label} must be positive and finite, got {value!r}")
    return out


def _has_illegal_ctrl(text: str) -> bool:
    return any(ch in _ILLEGAL_CTRL for ch in text)


def _validate_headers(headers: Mapping[str, str] | None) -> dict[str, str]:
    cleaned: dict[str, str] = {}
    if not headers:
        return cleaned
    for raw_k, raw_v in headers.items():
        key = str(raw_k)
        val = str(raw_v)
        if not key or _has_illegal_ctrl(key) or ":" in key or any(c.isspace() for c in key):
            raise ConfigurationError(f"invalid HTTP header name {key!r}")
        if _has_illegal_ctrl(val):
            raise ConfigurationError(f"HTTP header {key!r} contains illegal control characters")
        cleaned[key] = val
    return cleaned


def _socket_has_pending_eof(sock: socket.socket) -> bool:
    """Return True if a pooled idle socket is readable (EOF/RST/unexpected data)."""
    try:
        readable, _, _ = select.select([sock], [], [], 0)
        return bool(readable)
    except (OSError, ValueError):
        return True


@dataclass(frozen=True)
class RawHttpResponse:
    """Raw HTTP/1.1 response returned by `HttpTransport.request`."""

    status: int
    reason: str
    headers: dict[str, str]
    body: bytes

    def header(self, name: str) -> str | None:
        return self.headers.get(name.lower())


class StreamHttpResponse:
    """Closeable streaming HTTP/1.1 response returned by `HttpTransport.open_stream`."""

    def __init__(
        self,
        conn: http.client.HTTPConnection,
        resp: http.client.HTTPResponse,
    ) -> None:
        self._conn = conn
        self._resp = resp
        self.status = resp.status
        self.reason = resp.reason
        self.headers = {k.lower(): v for k, v in resp.getheaders()}
        self._closed = False

    def header(self, name: str) -> str | None:
        return self.headers.get(name.lower())

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        try:
            self._resp.close()
        except OSError:
            pass
        try:
            self._conn.close()
        except OSError:
            pass

    def __enter__(self) -> StreamHttpResponse:
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.close()

    def iter_event_lines(self) -> Iterator[str]:
        """Yield non-empty JSON payload lines from an NDJSON or SSE stream, closing on exit."""
        try:
            while not self._closed:
                try:
                    raw = self._resp.readline()
                except (OSError, http.client.HTTPException) as exc:
                    raise TransportError(f"HTTP stream read failed: {exc}") from exc
                if not raw:
                    break
                try:
                    line = raw.decode("utf-8", errors="strict").rstrip("\r\n").strip()
                except UnicodeDecodeError as exc:
                    raise TransportError(f"non-UTF-8 bytes in event stream: {exc}") from exc
                if not line or line.startswith(":"):
                    continue
                if line.startswith("data:"):
                    payload = line[5:].strip()
                    if payload:
                        yield payload
                    continue
                if line.startswith(("event:", "id:", "retry:")):
                    continue
                yield line
        finally:
            self.close()


class HttpTransport:
    """Thread-safe HTTP/1.1 connection pool over stdlib `http.client`."""

    def __init__(
        self,
        base_url: str,
        *,
        timeout: float = 30.0,
        pool_size: int = _MAX_POOL_SIZE,
        keep_alive: bool = True,
    ) -> None:
        raw = base_url.strip()
        if not raw:
            raise ConfigurationError("API URL must not be empty")
        if _has_illegal_ctrl(raw):
            raise ConfigurationError("API URL contains illegal control characters")

        try:
            parsed = urllib.parse.urlsplit(raw)
        except ValueError as exc:
            raise ConfigurationError(f"malformed API URL {base_url!r}: {exc}") from exc

        scheme = parsed.scheme.lower()
        if scheme not in ("http", "https"):
            raise ConfigurationError(
                f"unsupported API URL scheme {parsed.scheme!r} (expected 'http' or 'https')"
            )
        if parsed.username is not None or parsed.password is not None:
            raise ConfigurationError("API URL must not contain embedded userinfo/credentials")
        if parsed.query or parsed.fragment:
            raise ConfigurationError("API URL must not contain query parameters or fragments")
        if not parsed.hostname:
            raise ConfigurationError(f"API URL missing host: {base_url!r}")
        try:
            explicit_port = parsed.port
        except ValueError as exc:
            raise ConfigurationError(f"invalid port in API URL {base_url!r}: {exc}") from exc
        if explicit_port is not None:
            if explicit_port < 1 or explicit_port > 65535:
                raise ConfigurationError(f"API URL port out of range: {explicit_port}")
            port = explicit_port
        else:
            port = 443 if scheme == "https" else 80

        validated_timeout = _validate_timeout(timeout, "timeout")
        if isinstance(pool_size, bool) or int(pool_size) < 1:
            raise ConfigurationError("pool_size must be at least 1")

        self._scheme = scheme
        self._host = parsed.hostname
        self._port = port
        self._base_path = parsed.path.rstrip("/")
        self._timeout = validated_timeout
        self._pool_size = int(pool_size)
        self._keep_alive = bool(keep_alive)
        self.base_url = f"{scheme}://{parsed.netloc}{self._base_path}"

        self._lock = threading.Lock()
        self._pool: list[http.client.HTTPConnection] = []
        self._closed = False
        self._ssl_context: object | None = None

    @property
    def timeout(self) -> float:
        return self._timeout

    def _get_ssl_context(self) -> object:
        with self._lock:
            if self._ssl_context is None:
                import ssl  # Lazy import: keeps cold import time low for HTTP/local stack.

                self._ssl_context = ssl.create_default_context()
            return self._ssl_context

    def _ensure_open(self) -> None:
        with self._lock:
            if self._closed:
                raise TransportError("HTTP transport is closed")

    def _open_connection(self) -> http.client.HTTPConnection:
        self._ensure_open()
        if self._scheme == "https":
            conn: http.client.HTTPConnection = http.client.HTTPSConnection(
                self._host,
                self._port,
                timeout=self._timeout,
                context=self._get_ssl_context(),  # type: ignore[arg-type]
            )
        else:
            conn = http.client.HTTPConnection(
                self._host,
                self._port,
                timeout=self._timeout,
            )
        conn.connect()
        if conn.sock is not None:
            try:
                conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass
        return conn

    def _acquire(
        self,
        *,
        probe_stale: bool,
        force_fresh: bool = False,
    ) -> tuple[http.client.HTTPConnection, bool]:
        if force_fresh or not self._keep_alive:
            return self._open_connection(), False

        while True:
            with self._lock:
                if self._closed:
                    raise TransportError("HTTP transport is closed")
                conn = self._pool.pop() if self._pool else None
            if conn is None:
                return self._open_connection(), False
            if conn.sock is None:
                conn.close()
                continue
            if probe_stale and _socket_has_pending_eof(conn.sock):
                conn.close()
                continue
            return conn, True

    def _release(self, conn: http.client.HTTPConnection) -> None:
        if not self._keep_alive or conn.sock is None:
            conn.close()
            return
        if conn.timeout != self._timeout or conn.sock.gettimeout() != self._timeout:
            try:
                conn.sock.settimeout(self._timeout)
                conn.timeout = self._timeout
            except OSError:
                conn.close()
                return
        with self._lock:
            if self._closed or len(self._pool) >= self._pool_size:
                close_now = True
            else:
                self._pool.append(conn)
                close_now = False
        if close_now:
            conn.close()

    def _build_target(self, path: str) -> str:
        if _has_illegal_ctrl(path):
            raise ConfigurationError("HTTP request path contains illegal control characters")
        if not path.startswith("/"):
            path = "/" + path
        return f"{self._base_path}{path}"

    def request(
        self,
        method: str,
        path: str,
        *,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
        idempotent: bool | None = None,
        retry_on_fresh: bool = False,
    ) -> RawHttpResponse:
        """Perform an HTTP/1.1 request with safe pooled-socket recovery."""
        method_up = method.strip().upper()
        if not method_up or _has_illegal_ctrl(method_up) or any(c.isspace() for c in method_up):
            raise ConfigurationError(f"invalid HTTP method {method!r}")

        target = self._build_target(path)
        req_timeout = self._timeout if timeout is None else _validate_timeout(timeout, "timeout")
        caller_headers = _validate_headers(headers)

        # Merge caller headers case-insensitively so defaults never duplicate caller keys.
        lower_caller_keys = {k.lower() for k in caller_headers}
        req_headers: dict[str, str] = {}
        if "connection" not in lower_caller_keys:
            req_headers["Connection"] = "keep-alive" if self._keep_alive else "close"
        if "user-agent" not in lower_caller_keys:
            req_headers["User-Agent"] = "rvisor-python-sdk/0.1.0"
        if X_RVISOR_BINARY_VERSION_HEADER.lower() not in lower_caller_keys:
            req_headers[X_RVISOR_BINARY_VERSION_HEADER] = BINARY_VERSION_TAG
        req_headers.update(caller_headers)

        can_retry = (
            True
            if retry_on_fresh
            else (
                idempotent
                if idempotent is not None
                else (
                    method_up in _IDEMPOTENT_METHODS
                    or "idempotency-key" in lower_caller_keys
                )
            )
        )
        max_attempts = 2 if can_retry else 1
        last_exc: Exception | None = None

        for attempt in range(max_attempts):
            try:
                conn, reused = self._acquire(
                    probe_stale=not can_retry,
                    force_fresh=(attempt > 0),
                )
            except TransportError:
                raise
            except (OSError, http.client.HTTPException) as exc:
                raise TransportError(f"failed to connect to {self.base_url}: {exc}") from exc

            # Phase 1: send request & read response headers.
            # Retry once on a fresh socket for reused+idempotent requests, or on any lost
            # response when `retry_on_fresh=True` (end-to-end idempotent routes like tunnels).
            try:
                if conn.timeout != req_timeout:
                    conn.timeout = req_timeout
                if conn.sock is not None and conn.sock.gettimeout() != req_timeout:
                    conn.sock.settimeout(req_timeout)
                conn.request(method_up, target, body=body, headers=req_headers)
                resp = conn.getresponse()
            except (
                http.client.RemoteDisconnected,
                http.client.CannotSendRequest,
                ConnectionResetError,
                BrokenPipeError,
                ConnectionAbortedError,
                EOFError,
            ) as exc:
                conn.close()
                last_exc = exc
                if (reused or retry_on_fresh) and can_retry and attempt == 0:
                    continue
                raise TransportError(
                    f"HTTP {method_up} {target} failed on {self.base_url}: {exc}"
                ) from exc
            except (OSError, http.client.HTTPException) as exc:
                conn.close()
                raise TransportError(
                    f"HTTP {method_up} {target} failed on {self.base_url}: {exc}"
                ) from exc
            except BaseException:
                conn.close()
                raise

            # Phase 2: response headers received — never retry ordinary calls; retry once only
            # when `retry_on_fresh=True` and the socket drops mid-body.
            try:
                raw_body = resp.read()
                resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                status = resp.status
                reason = resp.reason
                will_close = resp.will_close
                if will_close or not self._keep_alive:
                    conn.close()
                else:
                    self._release(conn)
                return RawHttpResponse(
                    status=status,
                    reason=reason,
                    headers=resp_headers,
                    body=raw_body,
                )
            except (
                http.client.IncompleteRead,
                http.client.RemoteDisconnected,
                ConnectionResetError,
                BrokenPipeError,
                ConnectionAbortedError,
                EOFError,
            ) as exc:
                conn.close()
                last_exc = exc
                if retry_on_fresh and attempt == 0:
                    continue
                raise TransportError(
                    f"HTTP {method_up} {target} body read failed on {self.base_url}: {exc}"
                ) from exc
            except (OSError, http.client.HTTPException) as exc:
                conn.close()
                raise TransportError(
                    f"HTTP {method_up} {target} body read failed on {self.base_url}: {exc}"
                ) from exc
            except BaseException:
                conn.close()
                raise

        raise TransportError(
            f"HTTP {method_up} {target} failed on {self.base_url}: {last_exc}"
        )

    def open_stream(
        self,
        method: str,
        path: str,
        *,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
    ) -> StreamHttpResponse | RawHttpResponse:
        """Open a streaming HTTP/1.1 response on a fresh connection outside the pool.

        Returns `StreamHttpResponse` on HTTP 200, or `RawHttpResponse` (with connection closed)
        on any non-200 status so callers can raise structured `ApiError`s.
        """
        method_up = method.strip().upper()
        if not method_up or _has_illegal_ctrl(method_up) or any(c.isspace() for c in method_up):
            raise ConfigurationError(f"invalid HTTP method {method!r}")

        target = self._build_target(path)
        req_timeout = self._timeout if timeout is None else _validate_timeout(timeout, "timeout")
        caller_headers = _validate_headers(headers)
        lower_caller_keys = {k.lower() for k in caller_headers}
        req_headers: dict[str, str] = {"Connection": "close"}
        if "user-agent" not in lower_caller_keys:
            req_headers["User-Agent"] = "rvisor-python-sdk/0.1.0"
        if X_RVISOR_BINARY_VERSION_HEADER.lower() not in lower_caller_keys:
            req_headers[X_RVISOR_BINARY_VERSION_HEADER] = BINARY_VERSION_TAG
        req_headers.update(caller_headers)
        req_headers["Connection"] = "close"

        try:
            conn = self._open_connection()
        except TransportError:
            raise
        except (OSError, http.client.HTTPException) as exc:
            raise TransportError(f"failed to connect to {self.base_url}: {exc}") from exc

        try:
            if conn.timeout != req_timeout:
                conn.timeout = req_timeout
            if conn.sock is not None and conn.sock.gettimeout() != req_timeout:
                conn.sock.settimeout(req_timeout)
            conn.request(method_up, target, body=body, headers=req_headers)
            resp = conn.getresponse()
        except (OSError, http.client.HTTPException) as exc:
            conn.close()
            raise TransportError(
                f"HTTP {method_up} {target} failed on {self.base_url}: {exc}"
            ) from exc
        except BaseException:
            conn.close()
            raise

        if resp.status != 200:
            try:
                raw_body = resp.read()
                resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                status = resp.status
                reason = resp.reason
            except (OSError, http.client.HTTPException) as exc:
                conn.close()
                raise TransportError(
                    f"HTTP {method_up} {target} error body read failed on {self.base_url}: {exc}"
                ) from exc
            finally:
                resp.close()
                conn.close()
            return RawHttpResponse(
                status=status,
                reason=reason,
                headers=resp_headers,
                body=raw_body,
            )

        if timeout is None and conn.sock is not None:
            try:
                conn.sock.settimeout(None)
            except OSError:
                pass
        return StreamHttpResponse(conn, resp)

    def upgrade(
        self,
        path: str,
        protocol: str,
        *,
        headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
    ) -> tuple[socket.socket, bytes] | RawHttpResponse:
        """`GET path` asking to switch to `protocol`, on a fresh connection outside the pool.

        Returns the socket and any bytes that arrived after the `101` head, or the server's
        ordinary answer. The socket is left blocking with no timeout.
        """
        self._ensure_open()
        target = self._build_target(path)
        req_timeout = self._timeout if timeout is None else _validate_timeout(timeout, "timeout")
        validated_hdrs = _validate_headers(headers)
        lower_hdrs = {k.lower() for k in validated_hdrs}
        lines = [
            f"GET {target} HTTP/1.1",
            f"Host: {self._host}:{self._port}",
            "User-Agent: rvisor-python-sdk/0.1.0",
            "Connection: Upgrade",
            f"Upgrade: {protocol}",
        ]
        if X_RVISOR_BINARY_VERSION_HEADER.lower() not in lower_hdrs:
            lines.append(f"{X_RVISOR_BINARY_VERSION_HEADER}: {BINARY_VERSION_TAG}")
        lines.extend(f"{k}: {v}" for k, v in validated_hdrs.items())
        request = ("\r\n".join(lines) + "\r\n\r\n").encode("latin-1")
        try:
            sock = socket.create_connection((self._host, self._port), timeout=req_timeout)
        except OSError as exc:
            raise TransportError(f"failed to connect to {self.base_url}: {exc}") from exc
        try:
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            if self._scheme == "https":
                sock = self._get_ssl_context().wrap_socket(  # type: ignore[attr-defined]
                    sock, server_hostname=self._host
                )
            sock.sendall(request)
            buf = b""
            while b"\r\n\r\n" not in buf:
                chunk = sock.recv(65536)
                if not chunk:
                    raise TransportError(f"{self.base_url} closed the connection before answering {target}")
                buf += chunk
                if len(buf) > 65536:
                    raise TransportError(f"response head from {self.base_url} is too long")
            head, rest = buf.split(b"\r\n\r\n", 1)
            status_line, *header_lines = head.decode("latin-1").split("\r\n")
            parts = status_line.split(" ", 2)
            try:
                status = int(parts[1])
            except (IndexError, ValueError) as exc:
                raise TransportError(f"malformed status line {status_line!r}") from exc
            resp_headers: dict[str, str] = {}
            for line in header_lines:
                name, _, value = line.partition(":")
                resp_headers[name.strip().lower()] = value.strip()
            if status != 101:
                length = resp_headers.get("content-length")
                body = rest
                while length is None or len(body) < int(length):
                    chunk = sock.recv(65536)
                    if not chunk:
                        break
                    body += chunk
                sock.close()
                return RawHttpResponse(
                    status=status,
                    reason=parts[2] if len(parts) > 2 else "",
                    headers=resp_headers,
                    body=body if length is None else body[: int(length)],
                )
            if resp_headers.get("upgrade", "").lower() != protocol.lower():
                raise TransportError(
                    f"server switched to {resp_headers.get('upgrade', '')!r}, not {protocol!r}"
                )
            sock.settimeout(None)
            return sock, rest
        except OSError as exc:
            sock.close()
            raise TransportError(f"GET {target} failed on {self.base_url}: {exc}") from exc
        except BaseException:
            sock.close()
            raise

    def close(self) -> None:
        """Close all idle pooled sockets and prevent further requests."""
        with self._lock:
            self._closed = True
            conns = list(self._pool)
            self._pool.clear()
        for conn in conns:
            try:
                conn.close()
            except OSError:
                pass
