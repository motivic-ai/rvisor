"""Stdio and HTTP+SSE / Streamable HTTP transports for `rvisor-mcp`."""

from __future__ import annotations

import hmac
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import queue
import secrets
import sys
import threading
from typing import Any, BinaryIO
import urllib.parse

from .protocol import INVALID_REQUEST, SERVER_NAME, jsonrpc_error
from .server import RvisorMcpServer

MAX_FRAME_BYTES = 8 * 1024 * 1024  # 8 MiB
_SSE_QUEUE_MAXSIZE = 256


def run_stdio(
    server: RvisorMcpServer,
    stdin: BinaryIO | None = None,
    stdout: BinaryIO | None = None,
    *,
    max_line_bytes: int = MAX_FRAME_BYTES,
) -> None:
    """Run the newline-delimited JSON-RPC 2.0 MCP loop over stdio.

    Reads UTF-8 JSON-RPC lines from `stdin`, writes compact single-line JSON-RPC
    responses terminated by `\\n` to `stdout`, and never writes logs to `stdout`.
    """
    in_stream = sys.stdin.buffer if stdin is None else stdin
    out_stream = sys.stdout.buffer if stdout is None else stdout

    while True:
        line = in_stream.readline(max_line_bytes + 1)
        if not line:
            break

        if len(line) > max_line_bytes and not line.endswith(b"\n"):
            # Drain the remainder of the oversized line cleanly.
            while True:
                chunk = in_stream.readline(65536)
                if not chunk or chunk.endswith(b"\n"):
                    break
            err = jsonrpc_error(
                None,
                INVALID_REQUEST,
                f"JSON-RPC frame exceeds maximum size of {max_line_bytes} bytes",
            )
            payload = json.dumps(err, separators=(",", ":")).encode("utf-8") + b"\n"
            out_stream.write(payload)
            out_stream.flush()
            continue

        stripped = line.strip()
        if not stripped:
            continue

        response = server.handle_raw(stripped)
        if response is not None:
            out_stream.write(response + b"\n")
            out_stream.flush()


class _McpThreadingHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
    block_on_close = False


class McpHttpServer:
    """HTTP+SSE and Streamable HTTP server for `RvisorMcpServer`.

    Endpoints:
    - `GET /healthz`: unauthenticated liveness check (`200 {"status": "ok", "server": "rvisor-mcp"}`).
    - `GET /sse`: Server-Sent Events stream emitting `endpoint` and `message` events.
    - `POST /messages?session_id=<id>`: accepts JSON-RPC messages and delivers responses over SSE.
    - `POST /mcp`: Streamable HTTP synchronous JSON-RPC endpoint (`200` JSON or `202` for notifications).
    """

    def __init__(
        self,
        server: RvisorMcpServer,
        host: str = "127.0.0.1",
        port: int = 8765,
        *,
        auth_token: str | None = None,
        max_body_bytes: int = MAX_FRAME_BYTES,
        keepalive_interval_s: float = 15.0,
    ) -> None:
        self._mcp_server = server
        self._auth_token = auth_token if auth_token else None
        self._max_body_bytes = int(max_body_bytes)
        self._keepalive_interval_s = max(0.1, float(keepalive_interval_s))
        self._sessions: dict[str, queue.Queue[bytes | None]] = {}
        self._sessions_lock = threading.Lock()
        self._shutdown_event = threading.Event()
        self._thread: threading.Thread | None = None

        outer = self

        class _Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                # Never write access logs to stdout/stderr by default.
                return

            def _check_auth(self) -> bool:
                expected = outer._auth_token
                if expected is None:
                    return True
                header = self.headers.get("Authorization", "")
                if not header.startswith("Bearer "):
                    self._send_json(
                        HTTPStatus.UNAUTHORIZED,
                        {"error": "unauthorized", "message": "missing or invalid Bearer token"},
                        extra_headers={"WWW-Authenticate": "Bearer"},
                    )
                    return False
                token = header[len("Bearer ") :]
                if not hmac.compare_digest(token.encode("utf-8"), expected.encode("utf-8")):
                    self._send_json(
                        HTTPStatus.UNAUTHORIZED,
                        {"error": "unauthorized", "message": "invalid Bearer token"},
                        extra_headers={"WWW-Authenticate": "Bearer"},
                    )
                    return False
                return True

            def _send_json(
                self,
                status: int,
                obj: Any,
                *,
                extra_headers: dict[str, str] | None = None,
            ) -> None:
                body = json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
                self._send_bytes(
                    status,
                    body,
                    content_type="application/json",
                    extra_headers=extra_headers,
                )

            def _send_bytes(
                self,
                status: int,
                body: bytes,
                *,
                content_type: str | None = None,
                extra_headers: dict[str, str] | None = None,
            ) -> None:
                self.send_response(status)
                if content_type is not None:
                    self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                if extra_headers:
                    for k, v in extra_headers.items():
                        self.send_header(k, v)
                self.end_headers()
                if body:
                    self.wfile.write(body)
                    self.wfile.flush()

            def _read_bounded_body(self) -> bytes | None:
                raw_len = self.headers.get("Content-Length")
                if raw_len is not None:
                    try:
                        length = int(raw_len.strip())
                    except ValueError:
                        self._send_json(
                            HTTPStatus.BAD_REQUEST,
                            {"error": "bad_request", "message": "invalid Content-Length header"},
                        )
                        return None
                    if length < 0:
                        self._send_json(
                            HTTPStatus.BAD_REQUEST,
                            {"error": "bad_request", "message": "negative Content-Length"},
                        )
                        return None
                    if length > outer._max_body_bytes:
                        self._send_json(
                            HTTPStatus.REQUEST_ENTITY_TOO_LARGE,
                            {
                                "error": "payload_too_large",
                                "message": f"request body exceeds {outer._max_body_bytes} bytes",
                            },
                        )
                        return None
                    return self.rfile.read(length) if length > 0 else b""

                # Fallback when Content-Length is omitted.
                data = self.rfile.read(outer._max_body_bytes + 1)
                if len(data) > outer._max_body_bytes:
                    self._send_json(
                        HTTPStatus.REQUEST_ENTITY_TOO_LARGE,
                        {
                            "error": "payload_too_large",
                            "message": f"request body exceeds {outer._max_body_bytes} bytes",
                        },
                    )
                    return None
                return data

            def do_GET(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                if parsed.path == "/healthz":
                    self._send_json(
                        HTTPStatus.OK,
                        {"status": "ok", "server": SERVER_NAME},
                    )
                    return

                if parsed.path == "/sse":
                    if not self._check_auth():
                        return
                    self._handle_sse()
                    return

                self._send_json(HTTPStatus.NOT_FOUND, {"error": "not_found"})

            def do_POST(self) -> None:  # noqa: N802
                parsed = urllib.parse.urlsplit(self.path)
                if parsed.path == "/messages":
                    if not self._check_auth():
                        return
                    self._handle_messages(parsed.query)
                    return

                if parsed.path == "/mcp":
                    if not self._check_auth():
                        return
                    self._handle_streamable_mcp()
                    return

                self._send_json(HTTPStatus.NOT_FOUND, {"error": "not_found"})

            def _handle_sse(self) -> None:
                session_id = secrets.token_hex(16)
                session_q: queue.Queue[bytes | None] = queue.Queue(maxsize=_SSE_QUEUE_MAXSIZE)
                with outer._sessions_lock:
                    if outer._shutdown_event.is_set():
                        self._send_json(
                            HTTPStatus.SERVICE_UNAVAILABLE,
                            {"error": "shutting_down"},
                        )
                        return
                    outer._sessions[session_id] = session_q

                try:
                    self.send_response(HTTPStatus.OK)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Cache-Control", "no-cache")
                    self.send_header("Connection", "keep-alive")
                    self.send_header("X-Accel-Buffering", "no")
                    self.end_headers()

                    endpoint_event = (
                        f"event: endpoint\ndata: /messages?session_id={session_id}\n\n"
                    ).encode("utf-8")
                    self.wfile.write(endpoint_event)
                    self.wfile.flush()

                    while not outer._shutdown_event.is_set():
                        try:
                            item = session_q.get(timeout=outer._keepalive_interval_s)
                        except queue.Empty:
                            if outer._shutdown_event.is_set():
                                break
                            self.wfile.write(b": keepalive\n\n")
                            self.wfile.flush()
                            continue

                        if item is None:
                            break

                        frame = b"event: message\ndata: " + item + b"\n\n"
                        self.wfile.write(frame)
                        self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, OSError):
                    pass
                finally:
                    with outer._sessions_lock:
                        outer._sessions.pop(session_id, None)
                    self.close_connection = True

            def _handle_messages(self, query: str) -> None:
                params = urllib.parse.parse_qs(query, keep_blank_values=False)
                session_ids = params.get("session_id")
                if not session_ids or not session_ids[0]:
                    self._send_json(
                        HTTPStatus.NOT_FOUND,
                        {"error": "session_not_found", "message": "missing session_id"},
                    )
                    return
                session_id = session_ids[0]
                with outer._sessions_lock:
                    session_q = outer._sessions.get(session_id)
                if session_q is None:
                    self._send_json(
                        HTTPStatus.NOT_FOUND,
                        {"error": "session_not_found", "message": "unknown SSE session_id"},
                    )
                    return

                body = self._read_bounded_body()
                if body is None:
                    return

                try:
                    json.loads(body.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                    self._send_json(
                        HTTPStatus.BAD_REQUEST,
                        {"error": "invalid_json", "message": str(exc)},
                    )
                    return

                response = outer._mcp_server.handle_raw(body)
                if response is not None:
                    try:
                        session_q.put_nowait(response)
                    except queue.Full:
                        self._send_json(
                            HTTPStatus.SERVICE_UNAVAILABLE,
                            {"error": "session_queue_full"},
                        )
                        return

                self._send_json(HTTPStatus.ACCEPTED, {"accepted": True})

            def _handle_streamable_mcp(self) -> None:
                body = self._read_bounded_body()
                if body is None:
                    return

                try:
                    json.loads(body.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                    self._send_json(
                        HTTPStatus.BAD_REQUEST,
                        {"error": "invalid_json", "message": str(exc)},
                    )
                    return

                response = outer._mcp_server.handle_raw(body)
                if response is None:
                    self._send_bytes(HTTPStatus.ACCEPTED, b"")
                    return
                self._send_bytes(HTTPStatus.OK, response, content_type="application/json")

        self._httpd = _McpThreadingHTTPServer((host, int(port)), _Handler)

    @property
    def host(self) -> str:
        return str(self._httpd.server_address[0])

    @property
    def port(self) -> int:
        return int(self._httpd.server_address[1])

    @property
    def base_url(self) -> str:
        return f"http://{self.host}:{self.port}"

    @property
    def active_sessions(self) -> int:
        with self._sessions_lock:
            return len(self._sessions)

    def serve_forever(self, poll_interval: float = 0.1) -> None:
        self._httpd.serve_forever(poll_interval=poll_interval)

    def start_background(self) -> threading.Thread:
        """Start serving in a daemon thread and return the thread handle."""
        thread = threading.Thread(
            target=self.serve_forever,
            name="rvisor-mcp-http",
            daemon=True,
        )
        self._thread = thread
        thread.start()
        return thread

    def shutdown(self) -> None:
        """Signal all active SSE clients to close and stop the HTTP server promptly."""
        self._shutdown_event.set()
        with self._sessions_lock:
            queues = list(self._sessions.values())
        for q in queues:
            try:
                q.put_nowait(None)
            except queue.Full:
                try:
                    q.get_nowait()
                except queue.Empty:
                    pass
                try:
                    q.put_nowait(None)
                except queue.Full:
                    pass
        self._httpd.shutdown()
        if self._thread is not None:
            self._thread.join(timeout=5.0)
            self._thread = None

    def server_close(self) -> None:
        self._httpd.server_close()

    def close(self) -> None:
        self.shutdown()
        self.server_close()

    def __enter__(self) -> McpHttpServer:
        self.start_background()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()


def serve_sse(
    server: RvisorMcpServer,
    host: str = "127.0.0.1",
    port: int = 8765,
    *,
    auth_token: str | None = None,
    max_body_bytes: int = MAX_FRAME_BYTES,
) -> None:
    """Serve `RvisorMcpServer` over HTTP+SSE and Streamable HTTP until interrupted."""
    httpd = McpHttpServer(
        server,
        host=host,
        port=port,
        auth_token=auth_token,
        max_body_bytes=max_body_bytes,
    )
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        httpd.close()
