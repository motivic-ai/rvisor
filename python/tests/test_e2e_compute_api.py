"""Unit tests for the live control-plane `/v1/functions` and `/v1/triggers/cron`
cases wired into `e2e/run_e2e.py::run_compute_tier`.
"""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import sys
import threading
import unittest
from typing import Any

from test_functions_cron import _MockFunctionsCronServer

_REPO_ROOT = Path(__file__).resolve().parents[2]
_RUN_E2E_PATH = _REPO_ROOT / "e2e" / "run_e2e.py"


def _load_run_e2e() -> Any:
    spec = importlib.util.spec_from_file_location("rvisor_e2e_runner", _RUN_E2E_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


class _Always404Server:
    """Minimal HTTP/1.1 stub mimicking a sim/mock server without `/v1/functions` or `/v1/triggers/cron`."""

    def __init__(self) -> None:
        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def _send_404(self) -> None:
                body = json.dumps({"error": "not_found", "message": "unknown path"}).encode("utf-8")
                self.send_response(404)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:
                self._send_404()

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                if length > 0:
                    self.rfile.read(length)
                self._send_404()

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._server.server_address[1]}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def __enter__(self) -> _Always404Server:
        self._thread.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5.0)


class E2EComputeApiTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.e2e = _load_run_e2e()

    def _run_with_env(
        self,
        *,
        api_url: str | None,
        api_key: str | None = None,
        data_url: str | None = None,
        strict: bool = False,
    ) -> list[Any]:
        saved = {
            k: os.environ.get(k)
            for k in ("RVISOR_API_URL", "RVISOR_API_KEY", "RVISOR_API_KEY_FILE", "RVISOR_DATA_URL")
        }
        try:
            for k in saved:
                os.environ.pop(k, None)
            if api_url is not None:
                os.environ["RVISOR_API_URL"] = api_url
            if api_key is not None:
                os.environ["RVISOR_API_KEY"] = api_key
            if data_url is not None:
                os.environ["RVISOR_DATA_URL"] = data_url
            self.e2e.rvisor.reset_default_client()
            return self.e2e.run_compute_tier(strict=strict)
        finally:
            for k, v in saved.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v
            self.e2e.rvisor.reset_default_client()

    def test_compute_api_crud_cases_pass_without_data_url(self) -> None:
        with _MockFunctionsCronServer() as srv:
            results = self._run_with_env(
                api_url=srv.url,
                api_key="test-admin-key",
                data_url=None,
                strict=False,
            )
            by_name = {r.name: r for r in results}
            self.assertIn("functions_control_plane_crud", by_name)
            self.assertIn("cron_triggers_control_plane_crud", by_name)
            self.assertEqual(by_name["functions_control_plane_crud"].status, "pass", by_name["functions_control_plane_crud"])
            self.assertEqual(by_name["cron_triggers_control_plane_crud"].status, "pass", by_name["cron_triggers_control_plane_crud"])
            self.assertIn("internal=ok", by_name["functions_control_plane_crud"].detail)
            self.assertIn("internal=ok", by_name["cron_triggers_control_plane_crud"].detail)
            # Without RVISOR_DATA_URL, data-backed cases are guarded by a clean skip.
            self.assertIn("compute_data_service_available", by_name)
            self.assertEqual(by_name["compute_data_service_available"].status, "skip")
            # Both CRUD cases must leave the server completely clean.
            self.assertEqual(srv.functions, {})
            self.assertEqual(srv.triggers, {})

    def test_sim_or_mock_404_skips_in_non_strict_and_fails_in_strict(self) -> None:
        with _Always404Server() as srv:
            non_strict = {
                r.name: r
                for r in self._run_with_env(api_url=srv.url, data_url=None, strict=False)
            }
            self.assertEqual(non_strict["functions_control_plane_crud"].status, "skip")
            self.assertEqual(non_strict["cron_triggers_control_plane_crud"].status, "skip")

            strict = {
                r.name: r
                for r in self._run_with_env(api_url=srv.url, data_url=None, strict=True)
            }
            self.assertEqual(strict["functions_control_plane_crud"].status, "fail")
            self.assertEqual(strict["cron_triggers_control_plane_crud"].status, "fail")

    def test_missing_api_url_reports_availability_case(self) -> None:
        non_strict = {
            r.name: r
            for r in self._run_with_env(api_url=None, data_url=None, strict=False)
        }
        self.assertEqual(non_strict["compute_control_plane_api_available"].status, "skip")
        self.assertEqual(non_strict["compute_data_service_available"].status, "skip")

        strict = {
            r.name: r
            for r in self._run_with_env(api_url=None, data_url=None, strict=True)
        }
        self.assertEqual(strict["compute_control_plane_api_available"].status, "fail")
        self.assertEqual(strict["compute_data_service_available"].status, "fail")


if __name__ == "__main__":
    unittest.main()
