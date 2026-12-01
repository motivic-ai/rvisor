"""Unit and loopback tests for exec error mapping, timeout validation, and read timeouts."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import time
from typing import Any, Callable
import unittest

import rvisor as rvisor_pkg
from rvisor import (
    ApiError,
    Client,
    DEFAULT_EXEC_TIMEOUT_MS,
    ExecBusyError,
    ExecFailedError,
    ExecLimitError,
    ExecResult,
    ExecTimeoutError,
    MAX_EXEC_TIMEOUT_MS,
    NotFoundError,
    Sandbox,
    SandboxNotRunningError,
    TimeoutError as RvisorTimeoutError,
    TransportError,
    UnsupportedOperationError,
    rvisor,
)


class _ScriptedServer:
    """Ephemeral loopback HTTP/1.1 keep-alive server driven by a handler callback."""

    def __init__(
        self,
        handler: Callable[[str, str, bytes], tuple[int, bytes, str]],
    ) -> None:
        self.requests: list[tuple[str, str, bytes]] = []
        self._lock = threading.Lock()
        parent = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            disable_nagle_algorithm = True

            def log_message(self, format: str, *args: Any) -> None:
                pass

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length) if length > 0 else b""
                with parent._lock:
                    parent.requests.append((self.command, self.path, body))
                status, resp_body, content_type = handler(self.command, self.path, body)
                try:
                    self.send_response(status)
                    self.send_header("Content-Type", content_type)
                    self.send_header("Content-Length", str(len(resp_body)))
                    self.send_header("Connection", "keep-alive")
                    self.end_headers()
                    self.wfile.write(resp_body)
                except (BrokenPipeError, ConnectionResetError):
                    self.close_connection = True

            def do_GET(self) -> None:
                self._handle()

            def do_POST(self) -> None:
                self._handle()

        class Server(ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._srv = Server(("127.0.0.1", 0), Handler)
        host, port = self._srv.server_address
        self.url = f"http://{host}:{port}"
        self._thread = threading.Thread(target=self._srv.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._srv.shutdown()
        self._srv.server_close()
        self._thread.join(timeout=3.0)


def _json_reply(status: int, obj: dict[str, Any]) -> tuple[int, bytes, str]:
    return status, json.dumps(obj).encode("utf-8"), "application/json"


class ExecErrorsAndTimeoutsTests(unittest.TestCase):
    def test_package_root_and_namespace_exports(self) -> None:
        for name in (
            "ExecTimeoutError",
            "SandboxNotRunningError",
            "ExecLimitError",
            "ExecFailedError",
            "ExecBusyError",
        ):
            cls = getattr(rvisor_pkg, name)
            self.assertIs(getattr(rvisor, name), cls)
            self.assertIn(name, rvisor_pkg.__all__)
            self.assertTrue(issubclass(cls, ApiError))
        self.assertTrue(issubclass(ExecTimeoutError, RvisorTimeoutError))
        self.assertEqual(DEFAULT_EXEC_TIMEOUT_MS, 60_000)
        self.assertEqual(MAX_EXEC_TIMEOUT_MS, 3_600_000)

    def test_exec_error_mappings(self) -> None:
        next_reply: list[tuple[int, bytes, str]] = []
        srv = _ScriptedServer(lambda _m, _p, _b: next_reply.pop(0))
        try:
            with Client(srv.url) as client:
                # 408 exec_timeout with echoed timeout_ms
                next_reply.append(
                    _json_reply(
                        408,
                        {"error": "exec_timeout", "message": "command timed out", "timeout_ms": 450},
                    )
                )
                with self.assertRaises(ExecTimeoutError) as ctx:
                    client.exec_sandbox("0:1", ["/bin/sleep", "10"], timeout_ms=450)
                err = ctx.exception
                self.assertIsInstance(err, ApiError)
                self.assertIsInstance(err, RvisorTimeoutError)
                self.assertEqual(err.status, 408)
                self.assertEqual(err.code, "exec_timeout")
                self.assertEqual(err.message, "command timed out")
                self.assertEqual(err.timeout_ms, 450)

                # 408 exec_timeout without timeout_ms still maps cleanly
                next_reply.append(
                    (408, b"error=exec_timeout\nmessage=timed out\n", "text/plain")
                )
                with self.assertRaises(ExecTimeoutError) as ctx2:
                    client.exec_sandbox("0:1", ["/bin/sleep", "10"])
                self.assertIsNone(ctx2.exception.timeout_ms)
                self.assertEqual(ctx2.exception.status, 408)
                self.assertEqual(ctx2.exception.code, "exec_timeout")

                # 408 request_timeout (HTTP slow-read timeout) stays generic ApiError
                next_reply.append(
                    _json_reply(408, {"error": "request_timeout", "message": "slow body"})
                )
                with self.assertRaises(ApiError) as ctx3:
                    client.exec_sandbox("0:1", ["/bin/true"])
                self.assertIs(type(ctx3.exception), ApiError)
                self.assertNotIsInstance(ctx3.exception, RvisorTimeoutError)

                # 409 sandbox-not-running codes
                for code in (
                    "sandbox_exited",
                    "sandbox_not_ready",
                    "job_not_placed",
                    "worker_job_not_found",
                    "stale_placement",
                    "not_running",
                    "stale_term",
                ):
                    next_reply.append(_json_reply(409, {"error": code, "message": f"msg {code}"}))
                    with self.assertRaises(SandboxNotRunningError, msg=code) as c409:
                        client.exec_sandbox("0:1", ["/bin/true"])
                    self.assertEqual(c409.exception.status, 409)
                    self.assertEqual(c409.exception.code, code)
                    self.assertEqual(c409.exception.message, f"msg {code}")

                # 409 unknown / non-sandbox-state conflicts stay generic ApiError
                for code in ("conflict", "already_exists", "no_console", "unknown_conflict", None):
                    body = {"message": "other conflict"}
                    if code is not None:
                        body["error"] = code
                    next_reply.append(_json_reply(409, body))
                    with self.assertRaises(ApiError, msg=str(code)) as c_other:
                        client.exec_sandbox("0:1", ["/bin/true"])
                    self.assertIs(type(c_other.exception), ApiError)
                    self.assertEqual(c_other.exception.status, 409)

                # 413 output or input limit (by code and by status fallback)
                for code in ("exec_limit", "payload_too_large", "proxy_limit", None):
                    body = {"message": "too large"}
                    if code is not None:
                        body["error"] = code
                    next_reply.append(_json_reply(413, body))
                    with self.assertRaises(ExecLimitError, msg=str(code)) as c413:
                        client.exec_sandbox("0:1", ["/bin/true"])
                    self.assertEqual(c413.exception.status, 413)
                    self.assertEqual(c413.exception.code, code)

                # 422 exec_failed -> ExecFailedError
                next_reply.append(
                    _json_reply(422, {"error": "exec_failed", "message": "ENOENT"})
                )
                with self.assertRaises(ExecFailedError) as c422:
                    client.exec_sandbox("0:1", ["/no/such/bin"])
                self.assertEqual(c422.exception.status, 422)
                self.assertEqual(c422.exception.code, "exec_failed")
                self.assertEqual(c422.exception.message, "ENOENT")

                # 500 exec_failed (unexpected internal errno) stays generic ApiError
                next_reply.append(
                    _json_reply(500, {"error": "exec_failed", "message": "internal errno"})
                )
                with self.assertRaises(ApiError) as c500:
                    client.exec_sandbox("0:1", ["/bin/true"])
                self.assertIs(type(c500.exception), ApiError)
                self.assertEqual(c500.exception.status, 500)

                # 503 exec_busy -> ExecBusyError; other 503s stay generic ApiError
                next_reply.append(
                    _json_reply(503, {"error": "exec_busy", "message": "all slots full"})
                )
                with self.assertRaises(ExecBusyError) as c_busy:
                    client.exec_sandbox("0:1", ["/bin/true"])
                self.assertEqual(c_busy.exception.status, 503)
                self.assertEqual(c_busy.exception.code, "exec_busy")

                for code in ("worker_unavailable", "service_unavailable", "worker_not_found", None):
                    body = {"message": "try again"}
                    if code is not None:
                        body["error"] = code
                    next_reply.append(_json_reply(503, body))
                    with self.assertRaises(ApiError, msg=str(code)) as c503:
                        client.exec_sandbox("0:1", ["/bin/true"])
                    self.assertIs(type(c503.exception), ApiError)
                    self.assertEqual(c503.exception.status, 503)

                # Code-first dispatch beats generic status
                next_reply.append(
                    _json_reply(500, {"error": "exec_busy", "message": "proxied busy"})
                )
                with self.assertRaises(ExecBusyError) as c_code_first:
                    client.exec_sandbox("0:1", ["/bin/true"])
                self.assertEqual(c_code_first.exception.status, 500)

                # Existing 404, 501, and 502 mappings stay unchanged
                next_reply.append(_json_reply(404, {"error": "not_found", "message": "missing"}))
                with self.assertRaises(NotFoundError):
                    client.exec_sandbox("0:1", ["/bin/true"])

                next_reply.append(
                    _json_reply(501, {"error": "not_implemented", "message": "old warden"})
                )
                with self.assertRaises(UnsupportedOperationError):
                    client.exec_sandbox("0:1", ["/bin/true"])

                next_reply.append(
                    _json_reply(502, {"error": "exec_no_reply", "message": "unknown status"})
                )
                with self.assertRaises(ApiError) as c502:
                    client.exec_sandbox("0:1", ["/bin/true"])
                self.assertIs(type(c502.exception), ApiError)
                self.assertEqual(c502.exception.status, 502)
        finally:
            srv.close()

    def test_timeout_ms_validation_without_request_and_result_echo(self) -> None:
        def handler(_method: str, _path: str, body: bytes) -> tuple[int, bytes, str]:
            req = json.loads(body.decode("utf-8"))
            resolved = DEFAULT_EXEC_TIMEOUT_MS if req.get("timeout_ms") is None else req["timeout_ms"]
            return _json_reply(
                200,
                {"exit_code": 0, "stdout": "ok\n", "stderr": "", "timeout_ms": resolved},
            )

        srv = _ScriptedServer(handler)
        try:
            with Client(srv.url) as client:
                for bad in (0, -1, -100, MAX_EXEC_TIMEOUT_MS + 1, True, False, 1.5, "100"):
                    with self.assertRaises(ValueError, msg=f"bad={bad!r}"):
                        client.exec_sandbox("0:1", ["/bin/true"], timeout_ms=bad)  # type: ignore[arg-type]
                self.assertEqual(len(srv.requests), 0)

                # Sandbox.exec validation without request
                sb = Sandbox(
                    client=client,
                    _info=rvisor.SandboxInfo(job_id="0:1", state="running"),
                    _track=False,
                )
                with self.assertRaises(ValueError):
                    sb.exec("/bin/true", timeout=3601.0)
                with self.assertRaises(ValueError):
                    sb.exec("/bin/true", timeout=1.0, timeout_ms=1000)
                with self.assertRaises(ValueError):
                    sb.exec("/bin/true", timeout_ms=0)
                self.assertEqual(len(srv.requests), 0)

                # Valid bounds and omitted default
                res_default = client.exec_sandbox("0:1", ["/bin/true"])
                self.assertEqual(res_default.timeout_ms, DEFAULT_EXEC_TIMEOUT_MS)
                res_min = client.exec_sandbox("0:1", ["/bin/true"], timeout_ms=1)
                self.assertEqual(res_min.timeout_ms, 1)
                res_max = client.exec_sandbox("0:1", ["/bin/true"], timeout_ms=MAX_EXEC_TIMEOUT_MS)
                self.assertEqual(res_max.timeout_ms, MAX_EXEC_TIMEOUT_MS)
                res_sb = sb.exec("/bin/true", timeout_ms=500)
                self.assertEqual(res_sb.timeout_ms, 500)

            # Older API omitting timeout_ms still parses
            legacy = ExecResult.from_dict({"exit_code": 0, "stdout": "hi", "stderr": ""})
            self.assertIsNone(legacy.timeout_ms)
        finally:
            srv.close()

    def test_exec_read_timeout_uses_resolved_plus_15s_without_affecting_other_calls(self) -> None:
        delay_exec = 0.25
        delay_health = 0.25

        def handler(method: str, path: str, body: bytes) -> tuple[int, bytes, str]:
            if path.endswith("/exec"):
                time.sleep(delay_exec)
                req = json.loads(body.decode("utf-8"))
                resolved = DEFAULT_EXEC_TIMEOUT_MS if req.get("timeout_ms") is None else req["timeout_ms"]
                return _json_reply(200, {"exit_code": 0, "stdout": "", "stderr": "", "timeout_ms": resolved})
            if path == "/healthz":
                time.sleep(delay_health)
                return _json_reply(200, {"status": "ok"})
            return _json_reply(404, {"error": "not_found", "message": "not found"})

        srv = _ScriptedServer(handler)
        try:
            # Record exact timeout argument passed to HttpTransport.request.
            seen_timeouts: list[tuple[str, float | None]] = []
            with Client(srv.url, timeout=0.08) as client:
                orig_request = client._transport.request  # type: ignore[union-attr]

                def spy_request(method: str, path: str, **kwargs: Any) -> Any:
                    seen_timeouts.append((path, kwargs.get("timeout")))
                    return orig_request(method, path, **kwargs)

                client._transport.request = spy_request  # type: ignore[union-attr,method-assign]

                # Both omitted and explicit exec timeouts exceed the 0.08s default client timeout
                # and must succeed because exec uses resolved_timeout_ms + 15s.
                r1 = client.exec_sandbox("0:1", ["/bin/true"])
                self.assertEqual(r1.timeout_ms, DEFAULT_EXEC_TIMEOUT_MS)
                r2 = client.exec_sandbox("0:1", ["/bin/true"], timeout_ms=100)
                self.assertEqual(r2.timeout_ms, 100)

                # Subsequent health() on the same pooled connection must still use the 0.08s timeout
                # and time out against the 0.25s delay.
                with self.assertRaises(TransportError):
                    client.health()

            self.assertEqual(seen_timeouts[0], ("/v1/sandboxes/0:1/exec", 75.0))
            self.assertAlmostEqual(seen_timeouts[1][1] or 0.0, 15.1, places=6)
            self.assertEqual(seen_timeouts[2], ("/healthz", None))
        finally:
            srv.close()


if __name__ == "__main__":
    unittest.main()
