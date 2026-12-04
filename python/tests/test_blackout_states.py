"""Unit tests for `region_blackout` and `missing` job states in the Python SDK (Issue #689)."""

from __future__ import annotations

import http.server
import json
import threading
import unittest
from typing import Any

from rvisor import Client, Sandbox
from rvisor.admin import FrontendSandboxesSummary
from rvisor.types import SandboxInfo
from rvisor.errors import ApiError


class _SequenceHandler(http.server.BaseHTTPRequestHandler):
    responses: list[tuple[int, dict[str, Any]]] = []
    terminate_status: int = 200
    get_calls: int = 0
    terminate_calls: int = 0
    lock = threading.Lock()

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        return

    def _send_json(self, status: int, payload: dict[str, Any]) -> None:
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        with self.lock:
            idx = self.__class__.get_calls
            self.__class__.get_calls += 1
            seq = self.__class__.responses
            status, body = seq[min(idx, len(seq) - 1)]
        self._send_json(status, body)

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        if self.path.endswith("/terminate"):
            with self.lock:
                self.__class__.terminate_calls += 1
                status = self.__class__.terminate_status
            if status == 200:
                self._send_json(200, {"job_id": "job-0000000000000001", "status": "delivered"})
            else:
                self._send_json(
                    status,
                    {"error": "region_blackout", "message": "region unavailable"},
                )
            return
        self._send_json(404, {"error": "not_found", "message": "not found"})


def _start_sequence_server(
    responses: list[tuple[int, dict[str, Any]]],
    *,
    terminate_status: int = 200,
) -> tuple[http.server.ThreadingHTTPServer, str, type[_SequenceHandler]]:
    class Handler(_SequenceHandler):
        pass

    Handler.responses = list(responses)
    Handler.terminate_status = terminate_status
    Handler.get_calls = 0
    Handler.terminate_calls = 0
    Handler.lock = threading.Lock()

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    host, port = srv.server_address
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return srv, f"http://{host}:{port}", Handler


class TestBlackoutStates(unittest.TestCase):
    def test_sandbox_info_properties_and_region_parsing(self) -> None:
        blackout = SandboxInfo.from_dict(
            {
                "job_id": "job-000000000000001a",
                "state": "region_blackout",
                "region": "us-east-1",
                "tier": "on-demand",
            }
        )
        self.assertEqual(blackout.region, "us-east-1")
        self.assertFalse(blackout.is_exited)
        self.assertTrue(blackout.is_region_blackout)
        self.assertFalse(blackout.is_missing)
        self.assertTrue(blackout.is_unavailable)
        self.assertFalse(blackout.is_terminal)
        self.assertEqual(blackout.to_dict().get("region"), "us-east-1")

        missing = SandboxInfo.from_kv_text("job_id=job-000g000000000009\nstate=missing\nregion=eu-west-1\n")
        self.assertEqual(missing.region, "eu-west-1")
        self.assertFalse(missing.is_exited)
        self.assertFalse(missing.is_region_blackout)
        self.assertTrue(missing.is_missing)
        self.assertTrue(missing.is_unavailable)
        self.assertTrue(missing.is_terminal)

        running = SandboxInfo.from_dict({"job_id": "job-0000000000000001", "state": "running"})
        self.assertIsNone(running.region)
        self.assertNotIn("region", running.to_dict())
        self.assertFalse(running.is_exited)
        self.assertFalse(running.is_unavailable)
        self.assertFalse(running.is_terminal)

        exited = SandboxInfo.from_dict(
            {
                "job_id": "job-0000000000000002",
                "state": "exited",
                "exit": {
                    "reason": "exited",
                    "exit_code": 0,
                    "exited_at_unix_ms": 1000,
                    "exit_count": 1,
                },
            }
        )
        self.assertTrue(exited.is_exited)
        self.assertTrue(exited.is_terminal)
        self.assertFalse(exited.is_unavailable)

    def test_frontend_summary_defaults_and_counts(self) -> None:
        legacy = FrontendSandboxesSummary.from_dict(
            {"total": 2, "pending": 0, "placed": 0, "running": 1, "exited": 1}
        )
        self.assertEqual(legacy.region_blackout, 0)
        self.assertEqual(legacy.missing, 0)
        self.assertEqual(legacy.shard_count, 1)

        populated = FrontendSandboxesSummary.from_dict(
            {
                "total": 5,
                "pending": 0,
                "placed": 0,
                "running": 1,
                "exited": 1,
                "region_blackout": 2,
                "missing": 1,
                "shard_count": 3,
            }
        )
        self.assertEqual(populated.region_blackout, 2)
        self.assertEqual(populated.missing, 1)
        self.assertEqual(populated.shard_count, 3)

    def test_wait_for_exit_returns_immediately_on_blackout_by_default(self) -> None:
        srv, url, handler = _start_sequence_server(
            [(200, {"job_id": "job-0000000000000001", "state": "region_blackout", "region": "us-east-1"})]
        )
        try:
            with Client(url=url) as client:
                info = client.wait_for_exit("job-0000000000000001", timeout=2.0, poll_interval=0.01)
                self.assertTrue(info.is_region_blackout)
                self.assertFalse(info.is_exited)
                self.assertEqual(handler.get_calls, 1)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_wait_for_exit_returns_immediately_on_missing_even_with_wait_through(self) -> None:
        srv, url, handler = _start_sequence_server(
            [(200, {"job_id": "job-0000000000000001", "state": "missing", "region": "us-west-2"})]
        )
        try:
            with Client(url=url) as client:
                info = client.wait_for_exit(
                    "job-0000000000000001",
                    timeout=2.0,
                    poll_interval=0.01,
                    wait_through_blackout=True,
                )
                self.assertTrue(info.is_missing)
                self.assertTrue(info.is_terminal)
                self.assertEqual(handler.get_calls, 1)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_wait_through_blackout_polls_until_exit_via_sandbox_wait(self) -> None:
        srv, url, handler = _start_sequence_server(
            [
                (200, {"job_id": "job-0000000000000001", "state": "region_blackout", "region": "us-east-1"}),
                (200, {"job_id": "job-0000000000000001", "state": "region_blackout", "region": "us-east-1"}),
                (
                    200,
                    {
                        "job_id": "job-0000000000000001",
                        "state": "exited",
                        "region": "us-east-1",
                        "exit": {
                            "reason": "exited",
                            "exit_code": 0,
                            "exited_at_unix_ms": 1234,
                            "exit_count": 1,
                        },
                    },
                ),
            ]
        )
        try:
            with Client(url=url) as client:
                sb = Sandbox.from_id("job-0000000000000001", client=client)
                self.assertTrue(sb.info.is_region_blackout)
                final = sb.wait(timeout=2.0, poll_interval=0.01, wait_through_blackout=True)
                self.assertTrue(final.is_exited)
                self.assertEqual(final.exit.exit_code if final.exit else None, 0)
                self.assertEqual(handler.get_calls, 3)
        finally:
            srv.shutdown()
            srv.server_close()

    def test_sandbox_context_manager_handles_missing_and_blackout_cleanly(self) -> None:
        # 1. Missing sandbox: __exit__ skips terminate cleanly without calling server.
        srv1, url1, handler1 = _start_sequence_server(
            [(200, {"job_id": "job-0000000000000001", "state": "missing"})]
        )
        try:
            with Client(url=url1) as client:
                with Sandbox.from_id("job-0000000000000001", client=client) as sb:
                    self.assertTrue(sb.info.is_missing)
                self.assertEqual(handler1.terminate_calls, 0)
        finally:
            srv1.shutdown()
            srv1.server_close()

        # 2. Region blackout sandbox: __exit__ does not crash if terminate returns 503.
        srv2, url2, handler2 = _start_sequence_server(
            [(200, {"job_id": "job-0000000000000001", "state": "region_blackout"})],
            terminate_status=503,
        )
        try:
            with Client(url=url2) as client:
                with Sandbox.from_id("job-0000000000000001", client=client) as sb:
                    self.assertTrue(sb.info.is_region_blackout)
                self.assertEqual(handler2.terminate_calls, 1)
        finally:
            srv2.shutdown()
            srv2.server_close()

        # 3. Running sandbox: __exit__ still surfaces terminate errors normally.
        srv3, url3, _ = _start_sequence_server(
            [(200, {"job_id": "job-0000000000000001", "state": "running"})],
            terminate_status=503,
        )
        try:
            with Client(url=url3) as client:
                with self.assertRaises(ApiError):
                    with Sandbox.from_id("job-0000000000000001", client=client):
                        pass
        finally:
            srv3.shutdown()
            srv3.server_close()


if __name__ == "__main__":
    unittest.main()
