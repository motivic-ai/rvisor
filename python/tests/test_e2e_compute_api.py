"""Unit tests for the live control-plane `/v1/functions` and `/v1/triggers/cron`
cases wired into `e2e/run_e2e.py::run_compute_tier`.
"""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stdout
from typing import Any

from rvisor.sdk import reset_default_client
from test_functions_cron import _MockFunctionsCronServer
from test_tunnels import _FakeTunnelApiServer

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
        spec_digest: str | None = None,
        strict: bool = False,
    ) -> list[Any]:
        saved = {
            k: os.environ.get(k)
            for k in (
                "RVISOR_API_URL",
                "RVISOR_API_KEY",
                "RVISOR_API_KEY_FILE",
                "RVISOR_DATA_URL",
                "RVISOR_SPEC_DIGEST",
            )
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
            if spec_digest is not None:
                os.environ["RVISOR_SPEC_DIGEST"] = spec_digest
            reset_default_client()
            return self.e2e.run_compute_tier(strict=strict)
        finally:
            for k, v in saved.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v
            reset_default_client()

    def test_compute_api_crud_cases_pass_without_data_url(self) -> None:
        with _MockFunctionsCronServer() as srv:
            # Without seeded spec_digest, the replica-scaling case skips with a stated reason.
            no_spec = {
                r.name: r
                for r in self._run_with_env(
                    api_url=srv.url,
                    api_key="test-admin-key",
                    data_url=None,
                    spec_digest=None,
                    strict=False,
                )
            }
            self.assertEqual(no_spec["functions_control_plane_crud"].status, "pass")
            self.assertEqual(
                no_spec["function_revisions_scale_status_and_conflict"].status, "skip"
            )
            self.assertIn(
                "spec_digest", no_spec["function_revisions_scale_status_and_conflict"].detail
            )
            self.assertEqual(no_spec["cron_triggers_control_plane_crud"].status, "pass")
            self.assertEqual(srv.functions, {})
            self.assertEqual(srv.triggers, {})

            # With seeded spec_digest, it mints a tenant key for public calls and uses admin key for scale.
            srv.auth_log.clear()
            results = self._run_with_env(
                api_url=srv.url,
                api_key="test-admin-key",
                data_url=None,
                spec_digest="c" * 64,
                strict=False,
            )
            by_name = {r.name: r for r in results}
            self.assertIn("functions_control_plane_crud", by_name)
            self.assertIn("function_revisions_scale_status_and_conflict", by_name)
            self.assertIn("cron_triggers_control_plane_crud", by_name)
            self.assertEqual(by_name["functions_control_plane_crud"].status, "pass", by_name["functions_control_plane_crud"])
            self.assertEqual(
                by_name["function_revisions_scale_status_and_conflict"].status,
                "pass",
                by_name["function_revisions_scale_status_and_conflict"],
            )
            self.assertEqual(by_name["cron_triggers_control_plane_crud"].status, "pass", by_name["cron_triggers_control_plane_crud"])
            self.assertIn("internal=ok", by_name["functions_control_plane_crud"].detail)
            self.assertIn("internal=ok", by_name["cron_triggers_control_plane_crud"].detail)
            # Verify the minted tenant key was used for the rev-case public calls and admin key for scale.
            self.assertTrue(srv.tenant_keys, "expected case to mint a tenant key")
            tenant_tokens = set(srv.tenant_keys)
            rev_public_calls = [
                (m, p, tok)
                for (m, p, tok) in srv.auth_log
                if p.startswith("/v1/functions/e2e-fn-rev-")
            ]
            self.assertTrue(rev_public_calls, "expected public calls on e2e-fn-rev-*")
            for m, p, tok in rev_public_calls:
                self.assertIn(tok, tenant_tokens, f"expected tenant key on {m} {p}, got {tok!r}")
            scale_calls = [
                (m, p, tok)
                for (m, p, tok) in srv.auth_log
                if p == "/v1/internal/functions/scale"
            ]
            self.assertTrue(scale_calls, "expected internal scale calls")
            for m, p, tok in scale_calls:
                self.assertEqual(tok, "test-admin-key", f"expected admin key on {m} {p}")
            # Without RVISOR_DATA_URL, data-backed cases are guarded by a clean skip.
            self.assertIn("compute_data_service_available", by_name)
            self.assertEqual(by_name["compute_data_service_available"].status, "skip")
            # Both CRUD cases must leave the server completely clean.
            self.assertEqual(srv.functions, {})
            self.assertEqual(srv.triggers, {})

    def test_function_revisions_cleanup_leak_fails_case(self) -> None:
        orig_timeout = self.e2e._FUNCTION_CLEANUP_TIMEOUT_SECS
        self.e2e._FUNCTION_CLEANUP_TIMEOUT_SECS = 0.2
        try:
            with _MockFunctionsCronServer() as srv:
                # Force every delete on e2e-fn-rev-* to keep returning 409 so cleanup times out.
                orig_pop = srv.functions.pop

                class _StickyDict(dict):
                    def pop(self, key: Any, *args: Any) -> Any:
                        if isinstance(key, tuple) and str(key[1]).startswith("e2e-fn-rev-"):
                            srv.fail_delete_names.add(str(key[1]))
                            return None
                        return super().pop(key, *args)

                del orig_pop
                srv.functions = _StickyDict()
                # Also fail immediately when delete is called on e2e-fn-rev-* by hooking via fail_delete_names:
                orig_setitem = _StickyDict.__setitem__

                def _track_set(d: Any, k: Any, v: Any) -> None:
                    if isinstance(k, tuple) and str(k[1]).startswith("e2e-fn-rev-"):
                        srv.fail_delete_names.add(str(k[1]))
                    orig_setitem(d, k, v)

                _StickyDict.__setitem__ = _track_set  # type: ignore[method-assign]
                results = self._run_with_env(
                    api_url=srv.url,
                    api_key="test-admin-key",
                    data_url=None,
                    spec_digest="c" * 64,
                    strict=False,
                )
                by_name = {r.name: r for r in results}
                res = by_name["function_revisions_scale_status_and_conflict"]
                self.assertEqual(res.status, "fail", res)
                self.assertIn("leaked", res.detail)
        finally:
            self.e2e._FUNCTION_CLEANUP_TIMEOUT_SECS = orig_timeout

    def test_sim_or_mock_404_skips_in_non_strict_and_fails_in_strict(self) -> None:
        with _Always404Server() as srv:
            non_strict = {
                r.name: r
                for r in self._run_with_env(api_url=srv.url, data_url=None, strict=False)
            }
            self.assertEqual(non_strict["functions_control_plane_crud"].status, "skip")
            self.assertEqual(non_strict["function_revisions_scale_status_and_conflict"].status, "skip")
            self.assertEqual(non_strict["cron_triggers_control_plane_crud"].status, "skip")
            self.assertEqual(non_strict["version_endpoint_and_binary_version_header"].status, "skip")
            self.assertEqual(non_strict["sandbox_constraints_and_attach_ticket"].status, "skip")
            self.assertEqual(non_strict["workflows_control_plane_crud_and_run"].status, "skip")
            self.assertEqual(non_strict["bare_runtime_admin_only_enforcement"].status, "skip")
            self.assertEqual(non_strict["tunnel_get_or_create_stop_and_rotate"].status, "skip")

            strict = {
                r.name: r
                for r in self._run_with_env(api_url=srv.url, data_url=None, strict=True)
            }
            self.assertEqual(strict["functions_control_plane_crud"].status, "fail")
            self.assertEqual(strict["function_revisions_scale_status_and_conflict"].status, "fail")
            self.assertEqual(strict["cron_triggers_control_plane_crud"].status, "fail")
            self.assertEqual(strict["version_endpoint_and_binary_version_header"].status, "fail")
            self.assertEqual(strict["sandbox_constraints_and_attach_ticket"].status, "fail")
            self.assertEqual(strict["workflows_control_plane_crud_and_run"].status, "fail")
            self.assertEqual(strict["bare_runtime_admin_only_enforcement"].status, "fail")
            self.assertEqual(strict["tunnel_get_or_create_stop_and_rotate"].status, "fail")

    def test_tunnel_e2e_skip_on_404_and_405_and_cleanup_in_every_outcome(self) -> None:
        # 1) PUT answers 404 or 405 -> skips with exact stated reason and terminates the sandbox.
        for status in (404, 405):
            with _FakeTunnelApiServer() as srv:
                srv.sandboxes.clear()
                srv.put_tunnel_override_status = status
                results = self._run_with_env(api_url=srv.url, data_url=None, strict=False)
                by_name = {r.name: r for r in results}
                res = by_name["tunnel_get_or_create_stop_and_rotate"]
                self.assertEqual(res.status, "skip", res)
                self.assertIn(
                    "control plane does not implement /v1/sandboxes/<id>/tunnels",
                    res.detail,
                )
                # Nothing left behind: created sandbox was terminated.
                self.assertEqual(srv.sandboxes, {})
                self.assertEqual(srv.tunnels, {})

        # 2) Full fake routes -> passes and leaves nothing behind.
        with _FakeTunnelApiServer() as srv:
            srv.sandboxes.clear()
            results = self._run_with_env(api_url=srv.url, data_url=None, strict=False)
            by_name = {r.name: r for r in results}
            res = by_name["tunnel_get_or_create_stop_and_rotate"]
            self.assertEqual(res.status, "pass", res)
            self.assertEqual(srv.sandboxes, {})
            self.assertEqual(srv.tunnels, {})

        # 3) Mid-case failure (rotate returns 500) -> fails cleanly AND cleans up tunnel + sandbox.
        with _FakeTunnelApiServer() as srv:
            srv.sandboxes.clear()
            srv.rotate_override_status = 500
            results = self._run_with_env(api_url=srv.url, data_url=None, strict=False)
            by_name = {r.name: r for r in results}
            res = by_name["tunnel_get_or_create_stop_and_rotate"]
            self.assertEqual(res.status, "fail", res)
            self.assertEqual(srv.sandboxes, {})
            self.assertEqual(srv.tunnels, {})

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

    def test_client_env_preserves_rvisor_rpc_url(self) -> None:
        self.assertIn("RVISOR_RPC_URL", self.e2e._CLIENT_ENV_KEYS)
        with tempfile.TemporaryDirectory(prefix="rvisor-e2e-client-env-") as tmpdir:
            env_path = Path(tmpdir) / "client.env"
            env_path.write_text(
                "RVISOR_API_URL=http://127.0.0.1:8080\n"
                "RVISOR_API_KEY=rvk_test_key\n"
                "RVISOR_RPC_URL=rvrp://127.0.0.1:9090\n"
                "RVISOR_SPEC_DIGEST=" + ("a" * 64) + "\n"
                "UNRELATED_KEY=ignored\n",
                encoding="utf-8",
            )
            parsed = self.e2e._read_client_env(str(env_path))
            self.assertEqual(parsed["RVISOR_API_URL"], "http://127.0.0.1:8080")
            self.assertEqual(parsed["RVISOR_API_KEY"], "rvk_test_key")
            self.assertEqual(parsed["RVISOR_RPC_URL"], "rvrp://127.0.0.1:9090")
            self.assertEqual(parsed["RVISOR_SPEC_DIGEST"], "a" * 64)
            self.assertNotIn("UNRELATED_KEY", parsed)

    def test_client_env_keeps_distinct_default_and_shell_specs(self) -> None:
        default, shell = "a" * 64, "b" * 64
        with tempfile.TemporaryDirectory(prefix="rvisor-e2e-client-env-") as tmpdir:
            env_path = Path(tmpdir) / "client.env"
            env_path.write_text(
                f"RVISOR_API_URL=http://127.0.0.1:8080\n"
                f"RVISOR_SPEC_DIGEST={default}\n"
                f"RVISOR_SHELL_SPEC_DIGEST={shell}\n",
                encoding="utf-8",
            )
            parsed = self.e2e._read_client_env(str(env_path))
        self.assertEqual(parsed["RVISOR_SPEC_DIGEST"], default)
        self.assertEqual(parsed["RVISOR_SHELL_SPEC_DIGEST"], shell)
        pick = self.e2e._shell_spec_digest
        self.assertEqual(pick(None, None, parsed, {}), shell)
        self.assertEqual(pick(None, None, {"RVISOR_SPEC_DIGEST": default}, {}), default)
        self.assertEqual(pick(None, None, parsed, {"RVISOR_SHELL_SPEC_DIGEST": "c" * 64}), shell)
        self.assertEqual(pick(None, "d" * 64, parsed, {}), "d" * 64)
        self.assertEqual(pick("e" * 64, "d" * 64, parsed, {}), "e" * 64)
        self.assertIsNone(pick(None, None, {}, {}))

    def test_binary_version_in_banner_and_json_summary(self) -> None:
        self.assertEqual(self.e2e._BINARY_VERSION, "v1")
        json_buf = io.StringIO()
        with redirect_stdout(json_buf):
            rc = self.e2e.main(["--self-test", "--tier", "g1", "--json"])
        self.assertEqual(rc, 0, json_buf.getvalue())
        payload = json.loads(json_buf.getvalue())
        self.assertEqual(payload["binary_version"], "v1")
        self.assertEqual(payload["environment"]["binary_version"], "v1")

        banner_buf = io.StringIO()
        with redirect_stdout(banner_buf):
            rc = self.e2e.main(["--self-test", "--tier", "g1"])
        self.assertEqual(rc, 0, banner_buf.getvalue())
        first_line = banner_buf.getvalue().splitlines()[0]
        self.assertIn("=== rvisor e2e (v1,", first_line)


if __name__ == "__main__":
    unittest.main()
