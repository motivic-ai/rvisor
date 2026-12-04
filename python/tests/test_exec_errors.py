"""Unit and loopback tests for exec error mapping, timeout validation, and read timeouts."""

from __future__ import annotations

import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import socket
import threading
import time
from typing import Any, Callable
import unittest

import rvisor as rvisor_pkg
from rvisor import (
    ApiError,
    Client,
    ExecResult,
    NotFoundError,
    RvisorTimeoutError,
    Sandbox,
    TransportError,
)
from rvisor.errors import (
    ExecBusyError,
    ExecFailedError,
    ExecLimitError,
    ExecTimeoutError,
    SandboxNotRunningError,
    UnsupportedOperationError,
)
from rvisor.types import DEFAULT_EXEC_TIMEOUT_MS, MAX_EXEC_TIMEOUT_MS, SandboxInfo


Reply = tuple[int, bytes, str] | tuple[int, bytes, str, dict[str, str]]


class _ScriptedServer:
    """Ephemeral loopback HTTP/1.1 keep-alive server driven by a handler callback."""

    def __init__(
        self,
        handler: Callable[[str, str, bytes], Reply],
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
                reply = handler(self.command, self.path, body)
                if len(reply) == 4:
                    status, resp_body, content_type, extra_headers = reply
                else:
                    status, resp_body, content_type = reply
                    extra_headers = {}
                try:
                    self.send_response(status)
                    self.send_header("Content-Type", content_type)
                    self.send_header("Content-Length", str(len(resp_body)))
                    self.send_header("Connection", "keep-alive")
                    for hk, hv in extra_headers.items():
                        self.send_header(hk, hv)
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


def _json_reply(
    status: int,
    obj: dict[str, Any],
    headers: dict[str, str] | None = None,
) -> Reply:
    body = json.dumps(obj).encode("utf-8")
    if headers:
        return status, body, "application/json", headers
    return status, body, "application/json"


class ExecErrorsAndTimeoutsTests(unittest.TestCase):
    def test_package_root_and_namespace_exports(self) -> None:
        from rvisor import errors as errors_mod
        for name in (
            "ExecTimeoutError",
            "SandboxNotRunningError",
            "ExecLimitError",
            "ExecFailedError",
            "ExecBusyError",
        ):
            cls = getattr(errors_mod, name)
            self.assertTrue(issubclass(cls, ApiError))
        self.assertTrue(issubclass(ExecTimeoutError, RvisorTimeoutError))
        self.assertTrue(issubclass(RvisorTimeoutError, TimeoutError))
        self.assertEqual(DEFAULT_EXEC_TIMEOUT_MS, 60_000)
        self.assertEqual(MAX_EXEC_TIMEOUT_MS, 3_600_000)

    def test_exec_error_mappings(self) -> None:
        next_reply: list[Reply] = []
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
                    client.exec_sandbox("job-0000000000000001", ["/bin/sleep", "10"], timeout_ms=450)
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
                    client.exec_sandbox("job-0000000000000001", ["/bin/sleep", "10"])
                self.assertIsNone(ctx2.exception.timeout_ms)
                self.assertEqual(ctx2.exception.status, 408)
                self.assertEqual(ctx2.exception.code, "exec_timeout")

                # 408 request_timeout (HTTP slow-read timeout) stays generic ApiError
                next_reply.append(
                    _json_reply(408, {"error": "request_timeout", "message": "slow body"})
                )
                with self.assertRaises(ApiError) as ctx3:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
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
                ):
                    next_reply.append(_json_reply(409, {"error": code, "message": f"msg {code}"}))
                    with self.assertRaises(SandboxNotRunningError, msg=code) as c409:
                        client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertEqual(c409.exception.status, 409)
                    self.assertEqual(c409.exception.code, code)
                    self.assertEqual(c409.exception.message, f"msg {code}")

                # 409 stale_term, exec_request_refused, and unknown/other conflicts stay generic ApiError
                for code in (
                    "stale_term",
                    "exec_request_refused",
                    "conflict",
                    "already_exists",
                    "no_console",
                    "unknown_conflict",
                    None,
                ):
                    body: dict[str, Any] = {"message": "other conflict"}
                    if code is not None:
                        body["error"] = code
                    next_reply.append(_json_reply(409, body))
                    with self.assertRaises(ApiError, msg=str(code)) as c_other:
                        client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertIs(type(c_other.exception), ApiError)
                    self.assertEqual(c_other.exception.status, 409)
                    self.assertEqual(c_other.exception.code, code)

                # 413 output or input limit on /exec (by code and by status fallback)
                for code in ("exec_limit", "payload_too_large", "proxy_limit", None):
                    body = {"message": "too large"}
                    if code is not None:
                        body["error"] = code
                    next_reply.append(_json_reply(413, body))
                    with self.assertRaises(ExecLimitError, msg=str(code)) as c413:
                        client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertEqual(c413.exception.status, 413)
                    self.assertEqual(c413.exception.code, code)

                # 422 exec_failed -> ExecFailedError
                next_reply.append(
                    _json_reply(422, {"error": "exec_failed", "message": "ENOENT"})
                )
                with self.assertRaises(ExecFailedError) as c422:
                    client.exec_sandbox("job-0000000000000001", ["/no/such/bin"])
                self.assertEqual(c422.exception.status, 422)
                self.assertEqual(c422.exception.code, "exec_failed")
                self.assertEqual(c422.exception.message, "ENOENT")

                # 500 exec_failed (unexpected internal errno) stays generic ApiError
                next_reply.append(
                    _json_reply(500, {"error": "exec_failed", "message": "internal errno"})
                )
                with self.assertRaises(ApiError) as c500:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertIs(type(c500.exception), ApiError)
                self.assertEqual(c500.exception.status, 500)

                # 503 exec_busy -> ExecBusyError with Retry-After (and not retried)
                before_busy = len(srv.requests)
                next_reply.append(
                    _json_reply(
                        503,
                        {"error": "exec_busy", "message": "all slots full"},
                        headers={"Retry-After": "1"},
                    )
                )
                with self.assertRaises(ExecBusyError) as c_busy:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(len(srv.requests), before_busy + 1)
                self.assertEqual(c_busy.exception.status, 503)
                self.assertEqual(c_busy.exception.code, "exec_busy")
                self.assertEqual(c_busy.exception.retry_after_s, 1)

                # 503 exec_busy with Retry-After: 0
                next_reply.append(
                    _json_reply(
                        503,
                        {"error": "exec_busy", "message": "retry now"},
                        headers={"Retry-After": "0"},
                    )
                )
                with self.assertRaises(ExecBusyError) as c_busy0:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(c_busy0.exception.retry_after_s, 0)

                # 503 exec_busy without Retry-After
                next_reply.append(
                    _json_reply(503, {"error": "exec_busy", "message": "no header"})
                )
                with self.assertRaises(ExecBusyError) as c_busy_none:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertIsNone(c_busy_none.exception.retry_after_s)

                # 503 exec_busy with invalid Retry-After values
                for bad_ra in ("-1", "+1", "1.5", "Wed, 21 Oct 2015 07:28:00 GMT", "abc", "²"):
                    next_reply.append(
                        _json_reply(
                            503,
                            {"error": "exec_busy", "message": "bad header"},
                            headers={"Retry-After": bad_ra},
                        )
                    )
                    with self.assertRaises(ExecBusyError, msg=bad_ra) as c_busy_bad:
                        client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertIsNone(c_busy_bad.exception.retry_after_s)

                # Other 503s stay generic ApiError
                for code in ("worker_unavailable", "service_unavailable", "worker_not_found", None):
                    body = {"message": "try again"}
                    if code is not None:
                        body["error"] = code
                    next_reply.append(_json_reply(503, body))
                    with self.assertRaises(ApiError, msg=str(code)) as c503:
                        client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertIs(type(c503.exception), ApiError)
                    self.assertEqual(c503.exception.status, 503)

                # Code-first dispatch beats generic status
                next_reply.append(
                    _json_reply(500, {"error": "exec_busy", "message": "proxied busy"})
                )
                with self.assertRaises(ExecBusyError) as c_code_first:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(c_code_first.exception.status, 500)
                self.assertIsNone(c_code_first.exception.retry_after_s)

                # Existing 404, 501, and 502 mappings stay unchanged
                next_reply.append(_json_reply(404, {"error": "not_found", "message": "missing"}))
                with self.assertRaises(NotFoundError):
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])

                next_reply.append(
                    _json_reply(501, {"error": "not_implemented", "message": "old warden"})
                )
                with self.assertRaises(UnsupportedOperationError):
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])

                next_reply.append(
                    _json_reply(502, {"error": "exec_no_reply", "message": "unknown status"})
                )
                with self.assertRaises(ApiError) as c502:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertIs(type(c502.exception), ApiError)
                self.assertEqual(c502.exception.status, 502)
        finally:
            srv.close()

    def test_exec_limit_and_payload_too_large_scoping_and_non_413_codes(self) -> None:
        next_reply: list[Reply] = [
            # Code-matched exec_limit with a non-413 status on /exec -> ExecLimitError
            _json_reply(500, {"error": "exec_limit", "message": "limit via 500"}),
            # Code-matched payload_too_large with a non-413 status on /exec -> ExecLimitError
            _json_reply(400, {"error": "payload_too_large", "message": "too large via 400"}),
            # exec_limit is exec-specific by name and stays code-matched on non-exec routes
            _json_reply(500, {"error": "exec_limit", "message": "limit on health"}),
            # 413 payload_too_large on a non-exec route keeps generic ApiError mapping
            _json_reply(413, {"error": "payload_too_large", "message": "body too large"}),
            # Bare 413 on a non-exec route keeps generic ApiError mapping
            _json_reply(413, {"message": "bare 413 on health"}),
        ]
        srv = _ScriptedServer(lambda _m, _p, _b: next_reply.pop(0))
        try:
            with Client(srv.url) as client:
                with self.assertRaises(ExecLimitError) as c1:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(c1.exception.status, 500)
                self.assertEqual(c1.exception.code, "exec_limit")

                with self.assertRaises(ExecLimitError) as c2:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(c2.exception.status, 400)
                self.assertEqual(c2.exception.code, "payload_too_large")

                with self.assertRaises(ExecLimitError) as c3:
                    client.health()
                self.assertEqual(c3.exception.status, 500)
                self.assertEqual(c3.exception.code, "exec_limit")

                with self.assertRaises(ApiError) as c4:
                    client.health()
                self.assertIs(type(c4.exception), ApiError)
                self.assertEqual(c4.exception.status, 413)
                self.assertEqual(c4.exception.code, "payload_too_large")

                with self.assertRaises(ApiError) as c5:
                    client.health()
                self.assertIs(type(c5.exception), ApiError)
                self.assertEqual(c5.exception.status, 413)
                self.assertIsNone(c5.exception.code)
        finally:
            srv.close()

    def test_plain_text_and_json_timeout_ms_parsing_rejects_invalid_values(self) -> None:
        next_reply: list[Reply] = []
        # Plain-text ASCII digits
        next_reply.append(
            (408, b"error=exec_timeout\nmessage=timed out\ntimeout_ms=450\n", "text/plain")
        )
        # Plain-text non-ASCII / signed / fractional values must yield timeout_ms=None
        for bad in ("²", "٢", "+450", "-5", "1.5", "abc", ""):
            body = f"error=exec_timeout\nmessage=timed out\ntimeout_ms={bad}\n".encode("utf-8")
            next_reply.append((408, body, "text/plain"))
        # JSON 408 error body with wrong-type timeout_ms -> timeout_ms=None
        for bad_val in (True, False, -5, 1.5, "450", None):
            next_reply.append(
                _json_reply(
                    408,
                    {"error": "exec_timeout", "message": "timed out", "timeout_ms": bad_val},
                )
            )
        # JSON 200 body with wrong-type timeout_ms -> timeout_ms=None
        for bad_val in (True, False, -5, 1.5, "450", None):
            next_reply.append(
                _json_reply(
                    200,
                    {"exit_code": 0, "stdout": "", "stderr": "", "timeout_ms": bad_val},
                )
            )

        srv = _ScriptedServer(lambda _m, _p, _b: next_reply.pop(0))
        try:
            with Client(srv.url) as client:
                with self.assertRaises(ExecTimeoutError) as c_ok:
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(c_ok.exception.timeout_ms, 450)

                for _ in range(7):
                    with self.assertRaises(ExecTimeoutError) as c_txt:
                        client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertIsNone(c_txt.exception.timeout_ms)

                for _ in range(6):
                    with self.assertRaises(ExecTimeoutError) as c_json:
                        client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertIsNone(c_json.exception.timeout_ms)

                for _ in range(6):
                    res = client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertEqual(res.exit_code, 0)
                    self.assertIsNone(res.timeout_ms)
        finally:
            srv.close()

    def test_timeout_ms_and_sandbox_exec_timeout_validation_and_rounding(self) -> None:
        seen_timeout_ms: list[int | None] = []

        def handler(_method: str, _path: str, body: bytes) -> Reply:
            req = json.loads(body.decode("utf-8"))
            seen_timeout_ms.append(req.get("timeout_ms"))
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
                        client.exec_sandbox("job-0000000000000001", ["/bin/true"], timeout_ms=bad)  # type: ignore[arg-type]
                self.assertEqual(len(srv.requests), 0)

                sb = Sandbox(
                    client=client,
                    _info=SandboxInfo(job_id="job-0000000000000001", state="running"),
                    _track=False,
                )
                for bad_timeout in (
                    True,
                    False,
                    "10",
                    "1.5",
                    0,
                    0.0,
                    -0.0,
                    -1,
                    -0.5,
                    float("nan"),
                    float("inf"),
                    float("-inf"),
                    1e308,
                    10**400,
                    3600.0005,
                    3600.0001,
                    3601,
                    3601.0,
                ):
                    with self.assertRaises(ValueError, msg=f"timeout={bad_timeout!r}"):
                        sb.exec("/bin/true", timeout=bad_timeout)  # type: ignore[arg-type]
                with self.assertRaises(ValueError):
                    sb.exec("/bin/true", timeout=1.0, timeout_ms=1000)
                with self.assertRaises(ValueError):
                    sb.exec("/bin/true", timeout_ms=0)
                self.assertEqual(len(srv.requests), 0)

                # Valid bounds and omitted default
                res_default = client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(res_default.timeout_ms, DEFAULT_EXEC_TIMEOUT_MS)
                res_min = client.exec_sandbox("job-0000000000000001", ["/bin/true"], timeout_ms=1)
                self.assertEqual(res_min.timeout_ms, 1)
                res_max = client.exec_sandbox("job-0000000000000001", ["/bin/true"], timeout_ms=MAX_EXEC_TIMEOUT_MS)
                self.assertEqual(res_max.timeout_ms, MAX_EXEC_TIMEOUT_MS)
                res_sb = sb.exec("/bin/true", timeout_ms=500)
                self.assertEqual(res_sb.timeout_ms, 500)

                # Rounding rule for fractional milliseconds (round half to even, clamped below at 1 ms)
                seen_timeout_ms.clear()
                rounding_cases: list[tuple[int | float, int]] = [
                    (0.0001, 1),
                    (0.0004, 1),
                    (0.0014, 1),
                    (0.0015, 2),
                    (0.0025, 2),
                    (0.0026, 3),
                    (1, 1_000),
                    (3600, 3_600_000),
                    (3600.0, 3_600_000),
                ]
                for timeout_s, expected_ms in rounding_cases:
                    res = sb.exec("/bin/true", timeout=timeout_s)
                    self.assertEqual(res.timeout_ms, expected_ms, msg=f"timeout={timeout_s!r}")
                self.assertEqual(seen_timeout_ms, [ms for _, ms in rounding_cases])

            # Older API omitting timeout_ms still parses
            legacy = ExecResult.from_dict({"exit_code": 0, "stdout": "hi", "stderr": ""})
            self.assertIsNone(legacy.timeout_ms)
        finally:
            srv.close()

    def test_exec_read_timeout_formula_connect_timeout_and_pool_restoration(self) -> None:
        delay_exec = 0.25
        delay_health = 0.25

        def handler(method: str, path: str, body: bytes) -> Reply:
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
            # Small client timeout (0.08 s < exec read timeout): formula expands and preserves connect timeout.
            seen_timeouts: list[tuple[str, float | None]] = []
            connect_timeouts: list[float | None] = []
            orig_connect = http.client.HTTPConnection.connect

            def spy_connect(conn: http.client.HTTPConnection) -> None:
                connect_timeouts.append(conn.timeout)
                orig_connect(conn)

            http.client.HTTPConnection.connect = spy_connect  # type: ignore[method-assign]
            try:
                with Client(srv.url, timeout=0.08) as client:
                    transport = client._transport
                    assert transport is not None
                    orig_request = transport.request

                    def spy_request(method: str, path: str, **kwargs: Any) -> Any:
                        seen_timeouts.append((path, kwargs.get("timeout")))
                        return orig_request(method, path, **kwargs)

                    transport.request = spy_request  # type: ignore[method-assign]

                    r1 = client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                    self.assertEqual(r1.timeout_ms, DEFAULT_EXEC_TIMEOUT_MS)
                    # Fresh connection must have used the client's ordinary connect timeout (0.08 s).
                    self.assertEqual(connect_timeouts, [0.08])
                    # Pooled connection must have BOTH conn.timeout and sock.gettimeout() restored.
                    self.assertEqual(len(transport._pool), 1)
                    pooled = transport._pool[0]
                    self.assertEqual(pooled.timeout, 0.08)
                    assert pooled.sock is not None
                    self.assertEqual(pooled.sock.gettimeout(), 0.08)

                    r2 = client.exec_sandbox("job-0000000000000001", ["/bin/true"], timeout_ms=100)
                    self.assertEqual(r2.timeout_ms, 100)
                    r3 = client.exec_sandbox("job-0000000000000001", ["/bin/true"], snapshot=True)
                    self.assertEqual(r3.timeout_ms, DEFAULT_EXEC_TIMEOUT_MS)
                    r4 = client.exec_sandbox("job-0000000000000001", ["/bin/true"], timeout_ms=100, snapshot=True)
                    self.assertEqual(r4.timeout_ms, 100)

                    self.assertEqual(len(transport._pool), 1)
                    pooled = transport._pool[0]
                    self.assertEqual(pooled.timeout, 0.08)
                    assert pooled.sock is not None
                    self.assertEqual(pooled.sock.gettimeout(), 0.08)

                    # Subsequent health() on the same pooled connection must honor 0.08 s and time out.
                    with self.assertRaises(TransportError):
                        client.health()

                self.assertEqual(seen_timeouts[0], ("/v1/sandboxes/job-0000000000000001/exec", 100.0))
                self.assertAlmostEqual(seen_timeouts[1][1] or 0.0, 40.1, places=6)
                self.assertEqual(seen_timeouts[2], ("/v1/sandboxes/job-0000000000000001/exec", 160.0))
                self.assertAlmostEqual(seen_timeouts[3][1] or 0.0, 100.1, places=6)
                self.assertEqual(seen_timeouts[4], ("/healthz", None))

                # Large client timeout (150 s): never shortened by a smaller exec formula.
                large_seen: list[float | None] = []
                with Client(srv.url, timeout=150.0) as client:
                    transport = client._transport
                    assert transport is not None
                    orig_request = transport.request

                    def spy_large(method: str, path: str, **kwargs: Any) -> Any:
                        large_seen.append(kwargs.get("timeout"))
                        return orig_request(method, path, **kwargs)

                    transport.request = spy_large  # type: ignore[method-assign]

                    client.exec_sandbox("job-0000000000000001", ["/bin/true"], timeout_ms=100)
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"], timeout_ms=100, snapshot=True)
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"], snapshot=True)

                self.assertEqual(large_seen, [150.0, 150.0, 160.0])
            finally:
                http.client.HTTPConnection.connect = orig_connect  # type: ignore[method-assign]
        finally:
            srv.close()

    def test_exec_is_not_retried_when_connection_drops_mid_response(self) -> None:
        # Raw TCP server: first request (GET /healthz) warms the keep-alive pool; second request
        # (POST /exec) gets partial response headers+body and then the socket closes mid-response;
        # third request (POST /exec) closes immediately before headers. Neither exec may be retried.
        exec_count = 0
        count_lock = threading.Lock()
        stop = threading.Event()

        srv_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        srv_sock.bind(("127.0.0.1", 0))
        srv_sock.listen(8)
        srv_sock.settimeout(0.2)
        host, port = srv_sock.getsockname()
        url = f"http://{host}:{port}"

        def read_http_req(conn: socket.socket) -> str | None:
            buf = b""
            while b"\r\n\r\n" not in buf:
                chunk = conn.recv(4096)
                if not chunk:
                    return None
                buf += chunk
            head, rest = buf.split(b"\r\n\r\n", 1)
            lines = head.decode("latin-1").split("\r\n")
            content_len = 0
            for line in lines[1:]:
                if line.lower().startswith("content-length:"):
                    content_len = int(line.split(":", 1)[1].strip())
            while len(rest) < content_len:
                chunk = conn.recv(4096)
                if not chunk:
                    return None
                rest += chunk
            return lines[0]

        def serve() -> None:
            nonlocal exec_count
            while not stop.is_set():
                try:
                    conn, _ = srv_sock.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break
                with conn:
                    conn.settimeout(2.0)
                    while not stop.is_set():
                        req_line = read_http_req(conn)
                        if req_line is None:
                            break
                        if req_line.startswith("GET /healthz "):
                            body = b'{"status":"ok"}'
                            conn.sendall(
                                f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                                f"Content-Length: {len(body)}\r\nConnection: keep-alive\r\n\r\n".encode(
                                    "latin-1"
                                )
                                + body
                            )
                            continue
                        with count_lock:
                            exec_count += 1
                            n = exec_count
                        if n == 1:
                            # Send headers + partial body, then drop mid-response.
                            conn.sendall(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                                b"Content-Length: 100\r\nConnection: keep-alive\r\n\r\n"
                                b'{"exi'
                            )
                        # Close without finishing the response (and for n == 2, before headers).
                        break

        t = threading.Thread(target=serve, daemon=True)
        t.start()
        try:
            with Client(url) as client:
                # Warm the pool so the first exec runs over a reused keep-alive connection.
                self.assertEqual(client.health().status, "ok")
                with self.assertRaises(TransportError):
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(exec_count, 1)

                # Second exec drops before headers on a fresh socket; must also never retry.
                with self.assertRaises(TransportError):
                    client.exec_sandbox("job-0000000000000001", ["/bin/true"])
                self.assertEqual(exec_count, 2)
        finally:
            stop.set()
            srv_sock.close()
            t.join(timeout=3.0)


if __name__ == "__main__":
    unittest.main()
