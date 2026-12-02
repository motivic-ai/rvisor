"""Unit tests for service bearer tokens and ingress auth_mode in the Python SDK."""

from __future__ import annotations

import json
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from typing import Any

from rvisor import (
    Client,
    IssuedServiceToken,
    RevokedServiceToken,
    ServiceAuthMode,
    ServiceTokenList,
    ServiceTokenMetadata,
    rvisor,
)


class _MockApiServer:
    """Minimal local HTTP/1.1 mock server capturing requests on an ephemeral port."""

    def __init__(self, handler_fn: Any) -> None:
        self.requests: list[tuple[str, str, dict[str, Any] | None]] = []
        server_ref = self

        class _Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length", "0") or "0")
                raw_body = self.rfile.read(length) if length > 0 else b""
                parsed_body = json.loads(raw_body.decode("utf-8")) if raw_body else None
                server_ref.requests.append((self.command, self.path, parsed_body))
                status, payload = handler_fn(self.command, self.path, parsed_body)
                data = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = _handle
            do_POST = _handle
            do_DELETE = _handle

        self._httpd = HTTPServer(("127.0.0.1", 0), _Handler)
        self.url = f"http://127.0.0.1:{self._httpd.server_port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


class ServiceTokensTest(unittest.TestCase):
    def test_types_and_repr_redaction(self) -> None:
        self.assertEqual(ServiceAuthMode.coerce("public"), ServiceAuthMode.PUBLIC)
        self.assertEqual(ServiceAuthMode.coerce("bearer_token"), ServiceAuthMode.BEARER_TOKEN)
        self.assertEqual(ServiceAuthMode.coerce(ServiceAuthMode.PUBLIC), ServiceAuthMode.PUBLIC)
        with self.assertRaises(ValueError):
            ServiceAuthMode.coerce("invalid_mode")

        meta = ServiceTokenMetadata.from_dict(
            {
                "token_id": "tok-1",
                "tenant_id": 42,
                "scope": "service",
                "service_id": "svc-api",
                "label": "ci",
                "created_at_unix_ms": 12345,
            }
        )
        self.assertEqual(meta.token_id, "tok-1")
        self.assertEqual(meta.scope, "service")
        self.assertEqual(meta.service_id, "svc-api")

        issued = IssuedServiceToken.from_dict(
            {
                "token_id": "tok-1",
                "tenant_id": 42,
                "scope": "service",
                "service_id": "svc-api",
                "label": "ci",
                "created_at_unix_ms": 12345,
                "token": "rvst_tok-1.topsecretvalue",
            }
        )
        self.assertEqual(issued.token, "rvst_tok-1.topsecretvalue")
        self.assertEqual(issued.token_id, "tok-1")
        rendered = repr(issued)
        self.assertNotIn("rvst_tok-1.topsecretvalue", rendered)
        self.assertIn("[REDACTED]", rendered)

    def test_all_six_endpoints_and_ingress_auth_mode(self) -> None:
        def handler(method: str, path: str, body: dict[str, Any] | None) -> tuple[int, dict[str, Any]]:
            if (method, path) == ("POST", "/v1/services/svc-1/tokens?tenant_id=7"):
                return (
                    201,
                    {
                        "token_id": "t-svc",
                        "tenant_id": 7,
                        "scope": "service",
                        "service_id": "svc-1",
                        "label": (body or {}).get("label", ""),
                        "created_at_unix_ms": 100,
                        "token": "rvst_t-svc.secret1",
                    },
                )
            if (method, path) == ("GET", "/v1/services/svc-1/tokens?tenant_id=7"):
                return (
                    200,
                    {
                        "tenant_id": 7,
                        "tokens": [
                            {
                                "token_id": "t-svc",
                                "tenant_id": 7,
                                "scope": "service",
                                "service_id": "svc-1",
                                "label": "ci",
                                "created_at_unix_ms": 100,
                            }
                        ],
                    },
                )
            if (method, path) == ("DELETE", "/v1/services/svc-1/tokens/t-svc?tenant_id=7"):
                return 200, {"revoked": True, "token_id": "t-svc"}
            if (method, path) == ("POST", "/v1/service-tokens"):
                return (
                    201,
                    {
                        "token_id": "t-ws",
                        "tenant_id": 1,
                        "scope": "workspace",
                        "label": "",
                        "created_at_unix_ms": 200,
                        "token": "rvst_t-ws.secret2",
                    },
                )
            if (method, path) == ("GET", "/v1/service-tokens?tenant_id=9"):
                return (
                    200,
                    {
                        "tenant_id": 9,
                        "tokens": [
                            {
                                "token_id": "t-ws",
                                "tenant_id": 9,
                                "scope": "workspace",
                                "label": "ops",
                                "created_at_unix_ms": 200,
                            }
                        ],
                    },
                )
            if (method, path) == ("DELETE", "/v1/service-tokens/t-ws?tenant_id=9"):
                return 200, {"revoked": True, "token_id": "t-ws"}
            if (method, path) == ("POST", "/v1/ingress/routes"):
                return (
                    201,
                    {
                        "hostname": "web.apps.rvisor.local",
                        "tenant_id": 7,
                        "domain_kind": "platform_wildcard",
                        "exposure_mode": "shared_proxy",
                        "target": {
                            "kind": "single_job",
                            "job_id": "job-0000000000000005",
                            "network_id": 7,
                            "port": 8080,
                            "tls_mode": "terminate",
                            "auth_mode": "bearer_token",
                        },
                        "directory_version": 1,
                        "updated_at_unix_ms": 300,
                    },
                )
            return 404, {"error": "not_found", "message": f"unexpected {method} {path}"}

        srv = _MockApiServer(handler)
        try:
            client = Client(url=srv.url)
            try:
                issued_svc = client.issue_service_token("svc-1", label="ci", tenant_id=7)
                self.assertEqual(issued_svc.token_id, "t-svc")
                self.assertEqual(issued_svc.service_id, "svc-1")
                self.assertEqual(issued_svc.token, "rvst_t-svc.secret1")

                listed_svc = client.list_service_tokens("svc-1", tenant_id=7)
                self.assertIsInstance(listed_svc, ServiceTokenList)
                self.assertEqual(listed_svc.tenant_id, 7)
                self.assertEqual(len(listed_svc.tokens), 1)

                revoked_svc = client.revoke_service_token("svc-1", "t-svc", tenant_id=7)
                self.assertIsInstance(revoked_svc, RevokedServiceToken)
                self.assertTrue(revoked_svc.revoked)

                # Also exercise via rvisor.tokens namespace
                issued_ws = rvisor.tokens.issue_workspace_service_token(client=client)
                self.assertEqual(issued_ws.scope, "workspace")
                self.assertIsNone(issued_ws.service_id)

                listed_ws = rvisor.tokens.list_workspace_service_tokens(tenant_id=9, client=client)
                self.assertEqual(listed_ws.tenant_id, 9)
                self.assertEqual(len(listed_ws.tokens), 1)

                revoked_ws = rvisor.tokens.revoke_workspace_service_token(
                    "t-ws", tenant_id=9, client=client
                )
                self.assertTrue(revoked_ws.revoked)
                self.assertEqual(revoked_ws.token_id, "t-ws")

                # Ingress route upsert with auth_mode
                route = rvisor.ingress.upsert_route(
                    "web.apps.rvisor.local",
                    job_id="job-0000000000000005",
                    port=8080,
                    auth_mode=ServiceAuthMode.BEARER_TOKEN,
                    client=client,
                )
                self.assertEqual(route.auth_mode, ServiceAuthMode.BEARER_TOKEN)
                self.assertEqual(
                    srv.requests[-1][2]["target"]["auth_mode"],  # type: ignore[index]
                    "bearer_token",
                )
            finally:
                client.close()
        finally:
            srv.close()

    def test_validation_errors(self) -> None:
        client = Client(url="http://127.0.0.1:1")
        try:
            with self.assertRaises(ValueError):
                client.issue_service_token("../bad")
            with self.assertRaises(ValueError):
                client.list_service_tokens("svc-1", tenant_id=0)
            with self.assertRaises(ValueError):
                client.revoke_service_token("svc-1", "bad/id")
            with self.assertRaises(ValueError):
                client.issue_workspace_service_token(tenant_id=0)
            with self.assertRaises(ValueError):
                client.list_workspace_service_tokens(tenant_id=0)
            with self.assertRaises(ValueError):
                client.revoke_workspace_service_token("bad?id")
            with self.assertRaises(ValueError):
                client.upsert_ingress_route(
                    "web.apps.rvisor.local", job_id="job-0000000000000001", auth_mode="invalid"
                )
        finally:
            client.close()


if __name__ == "__main__":
    unittest.main()
