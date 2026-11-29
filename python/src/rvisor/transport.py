"""Thread-safe zero-dependency HTTP/1.1 keep-alive transport for the rvisor Python SDK.

Design chosen by measurement (`python/benchmarks/transport_bench.py`, recorded in
`python/BENCHMARKS.md`):
- Uses stdlib `http.client.HTTPConnection` (and lazy-imported `ssl` +
  `HTTPSConnection` only for `https://` URLs so HTTP import latency stays minimal).
- Pools idle connections in a bounded LIFO `list` protected by a `threading.Lock`,
  with `TCP_NODELAY` enabled on connect.
- Avoids per-request `select()`/`MSG_PEEK` overhead (note: CPython's
  `sock.recv(1, MSG_PEEK | MSG_DONTWAIT)` on a socket with a timeout still blocks in
  `internal_select` for the full timeout!). Instead, stale keep-alive sockets closed
  by the server while idle are detected lazily on `RemoteDisconnected` /
  `BadStatusLine` / `ConnectionResetError` / `BrokenPipeError` and transparently
  reconnected once.
"""

from __future__ import annotations

from dataclasses import dataclass
import http.client
import socket
import threading
import urllib.parse
from typing import Mapping

from .errors import ConfigurationError, TransportError


_MAX_POOL_SIZE = 16


@dataclass(frozen=True)
class RawHttpResponse:
    """Raw HTTP/1.1 response returned by `HttpTransport.request`."""

    status: int
    reason: str
    headers: dict[str, str]
    body: bytes

    def header(self, name: str) -> str | None:
        return self.headers.get(name.lower())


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
        if any(ch in raw for ch in ("\r", "\n", "\x00")):
            raise ConfigurationError("API URL contains illegal control characters")

        parsed = urllib.parse.urlsplit(raw)
        scheme = parsed.scheme.lower()
        if scheme not in ("http", "https"):
            raise ConfigurationError(
                f"unsupported API URL scheme {parsed.scheme!r} (expected 'http' or 'https')"
            )
        if not parsed.hostname:
            raise ConfigurationError(f"API URL missing host: {base_url!r}")
        try:
            port = parsed.port or (443 if scheme == "https" else 80)
        except ValueError as exc:
            raise ConfigurationError(f"invalid port in API URL {base_url!r}: {exc}") from exc

        if timeout <= 0:
            raise ConfigurationError("timeout must be positive")
        if pool_size < 1:
            raise ConfigurationError("pool_size must be at least 1")

        self._scheme = scheme
        self._host = parsed.hostname
        self._port = port
        self._base_path = parsed.path.rstrip("/")
        self._timeout = float(timeout)
        self._pool_size = int(pool_size)
        self._keep_alive = bool(keep_alive)
        self.base_url = f"{scheme}://{parsed.netloc}{self._base_path}"

        self._lock = threading.Lock()
        self._pool: list[http.client.HTTPConnection] = []
        self._closed = False
        self._ssl_context: object | None = None

    def _get_ssl_context(self) -> object:
        if self._ssl_context is None:
            import ssl  # Lazy import: keeps cold import time low for HTTP/local stack.

            self._ssl_context = ssl.create_default_context()
        return self._ssl_context

    def _open_connection(self) -> http.client.HTTPConnection:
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

    def _acquire(self) -> tuple[http.client.HTTPConnection, bool]:
        if self._keep_alive:
            with self._lock:
                if self._closed:
                    raise TransportError("HTTP transport is closed")
                while self._pool:
                    conn = self._pool.pop()
                    if conn.sock is not None:
                        return conn, True
                    conn.close()
        return self._open_connection(), False

    def _release(self, conn: http.client.HTTPConnection) -> None:
        if not self._keep_alive or conn.sock is None:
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
    ) -> RawHttpResponse:
        """Perform an HTTP/1.1 request, transparently recovering from stale pooled sockets."""
        target = self._build_target(path)
        req_headers = {
            "Connection": "keep-alive" if self._keep_alive else "close",
            "User-Agent": "rvisor-python-sdk/0.1.0",
        }
        if headers:
            req_headers.update(headers)

        req_timeout = self._timeout if timeout is None else float(timeout)
        last_exc: Exception | None = None

        for attempt in range(2):
            try:
                conn, reused = self._acquire()
            except (OSError, http.client.HTTPException) as exc:
                raise TransportError(f"failed to connect to {self.base_url}: {exc}") from exc

            try:
                if conn.sock is not None and req_timeout != self._timeout:
                    conn.sock.settimeout(req_timeout)
                conn.request(method, target, body=body, headers=req_headers)
                resp = conn.getresponse()
                raw_body = resp.read()
                resp_headers = {k.lower(): v for k, v in resp.getheaders()}
                status = resp.status
                reason = resp.reason
                will_close = resp.will_close
                if conn.sock is not None and req_timeout != self._timeout:
                    conn.sock.settimeout(self._timeout)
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
                http.client.RemoteDisconnected,
                http.client.BadStatusLine,
                http.client.CannotSendRequest,
                ConnectionResetError,
                BrokenPipeError,
                ConnectionAbortedError,
            ) as exc:
                conn.close()
                last_exc = exc
                if reused and attempt == 0:
                    # Pooled idle socket was closed by the peer; retry once on a fresh TCP socket.
                    continue
                raise TransportError(
                    f"HTTP {method} {target} failed on {self.base_url}: {exc}"
                ) from exc
            except (OSError, http.client.HTTPException) as exc:
                conn.close()
                raise TransportError(
                    f"HTTP {method} {target} failed on {self.base_url}: {exc}"
                ) from exc

        raise TransportError(
            f"HTTP {method} {target} failed on {self.base_url}: {last_exc}"
        )

    def close(self) -> None:
        """Close all idle pooled sockets."""
        with self._lock:
            self._closed = True
            conns = list(self._pool)
            self._pool.clear()
        for conn in conns:
            try:
                conn.close()
            except OSError:
                pass
