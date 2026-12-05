"""Cross-SDK conformance tests for `rvisor._generated` against `conformance/sdk_conformance.json`."""

from __future__ import annotations

import http.server
import json
import threading
import unittest
import urllib.parse
from pathlib import Path
from typing import Any, Dict, Optional

from rvisor import _generated as gen

SPEC_PATH = Path(__file__).resolve().parents[2] / "conformance" / "sdk_conformance.json"


class _MockServer:
    def __init__(self) -> None:
        self.captured: Optional[Dict[str, Any]] = None
        self.mock_status = 200
        self.mock_response: Any = {}
        self.mock_response_format = "json"
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw_body = self.rfile.read(length).decode("utf-8") if length > 0 else ""
                parsed = urllib.parse.urlsplit(self.path)
                query = {
                    k: vals[0]
                    for k, vals in urllib.parse.parse_qs(parsed.query, keep_blank_values=True).items()
                }
                outer.captured = {
                    "method": self.command,
                    "pathname": parsed.path,
                    "query": query,
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    "raw_body": raw_body,
                }
                if outer.mock_response_format == "bytes":
                    payload = str(outer.mock_response).encode("utf-8")
                    content_type = "application/octet-stream"
                else:
                    payload = json.dumps(outer.mock_response).encode("utf-8")
                    content_type = "application/json"
                self.send_response(outer.mock_status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            do_GET = _handle
            do_POST = _handle
            do_PUT = _handle
            do_PATCH = _handle
            do_DELETE = _handle

            def log_message(self, format: str, *args: Any) -> None:
                return

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base_url = f"http://127.0.0.1:{self._httpd.server_port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


def _invoke(client: gen.GeneratedHttpClient, case: Dict[str, Any]) -> Any:
    op = case["operation"]
    ep = gen.ENDPOINTS[op]
    path_params = case.get("path_params", {})
    query = case.get("query", {})
    req_body = case.get("request_body")
    idem = case.get("idempotency_key")

    fn = getattr(client, op)
    args = list(path_params.values())
    if ep["request"] is not None:
        if req_body is not None:
            req_cls = getattr(gen, ep["request"])
            args.append(req_cls.from_dict(req_body))
        else:
            args.append(None)
    kwargs: Dict[str, Any] = dict(query)
    if ep["idempotent"] and idem is not None:
        kwargs["idempotency_key"] = idem
    return fn(*args, **kwargs)


class GeneratedConformanceTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.spec = json.loads(SPEC_PATH.read_text(encoding="utf-8"))
        cls.server = _MockServer()

    @classmethod
    def tearDownClass(cls) -> None:
        cls.server.close()

    def test_schema_surface(self) -> None:
        self.assertEqual(len(gen.ENDPOINTS), 106)
        self.assertEqual(gen.IDEMPOTENCY_KEY_HEADER, "Idempotency-Key")
        for ep in gen.ENDPOINTS.values():
            self.assertFalse(ep["path"].startswith("/v1/frontend"))
            self.assertFalse(ep["path"].startswith("/v1/server-templates"))
            self.assertFalse(ep["path"].startswith("/v1/sandboxes/{"))

    def test_all_conformance_cases(self) -> None:
        client = gen.GeneratedHttpClient(self.server.base_url, api_key="test-api-key")
        for case in self.spec["cases"]:
            with self.subTest(case=case["id"]):
                self.server.captured = None
                self.server.mock_status = case["mock_status"]
                self.server.mock_response = case["mock_response"]
                self.server.mock_response_format = case.get("response_format", "json")

                if case.get("expect_error"):
                    with self.assertRaises(gen.GeneratedApiError) as ctx:
                        _invoke(client, case)
                    self.assertEqual(ctx.exception.status, case["expect_error"]["status"])
                    self.assertEqual(ctx.exception.code, case["expect_error"]["code"])
                else:
                    result = _invoke(client, case)
                    if case.get("response_format") == "bytes":
                        self.assertEqual(result, str(case["mock_response"]).encode("utf-8"))
                    else:
                        self.assertEqual(result.to_dict(), case["mock_response"])

                cap = self.server.captured
                self.assertIsNotNone(cap)
                assert cap is not None
                self.assertEqual(cap["method"], case["expect_method"])
                self.assertEqual(cap["pathname"], case["expect_path"])
                self.assertEqual(cap["query"], case["expect_query"])
                self.assertEqual(cap["headers"].get("authorization"), "Bearer test-api-key")
                for hk, hv in case.get("expect_headers", {}).items():
                    self.assertEqual(cap["headers"].get(hk.lower()), hv)
                if case.get("expect_empty_body"):
                    self.assertEqual(cap["raw_body"], "")
                elif case.get("request_body") is not None:
                    self.assertEqual(json.loads(cap["raw_body"]), case["request_body"])

    def test_build_url_uses_rfc3986_percent_encoding_for_spaces(self) -> None:
        client = gen.GeneratedHttpClient(self.server.base_url, api_key="test-api-key")
        url = client._build_url(
            "/v1/jobs/sbx-1/fs/file",
            {"path": "/workspace/my file.txt", "as_root": True},
        )
        self.assertIn("path=%2Fworkspace%2Fmy%20file.txt", url)
        self.assertIn("as_root=true", url)
        self.assertNotIn("+", url)


if __name__ == "__main__":
    unittest.main()
