"""Unit, validation, redaction, and HTTP roundtrip tests for M6 ingress TLS certs & ACME HTTP-01."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import unittest
from typing import Any
from urllib.parse import parse_qs, urlparse

from rvisor import NotFoundError
from rvisor.ids import ID_PREFIX_CERT, format_opaque_id_u64
from rvisor.admin import (
    AcmeChallenge,
    AdminClient as Client,
    CertificateList,
    CertificateMetadata,
    StoreCertificateRequest,
)


SAMPLE_CERT_PEM = "-----BEGIN CERTIFICATE-----\nMIIBPYCERTDATA\n-----END CERTIFICATE-----\n"
SECRET_KEY_SENTINEL = "PY_SUPER_SECRET_PRIVATE_KEY_99999"
SAMPLE_KEY_PEM = (
    "-----BEGIN PRIVATE KEY-----\n"
    f"{SECRET_KEY_SENTINEL}\n"
    "-----END PRIVATE KEY-----\n"
)


class _MockIngressCertsServer:
    """In-process HTTP/1.1 mock implementing `/v1/ingress/acme/*` and `/v1/ingress/certs*`."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.dir_version = 0
        self.next_cert_seq = 100
        self.acme: dict[tuple[str, str], str] = {}
        self.certs: dict[tuple[int, str], dict[str, Any]] = {}
        self.last_requests: list[tuple[str, str]] = []
        parent = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def _send_json(self, status: int, payload: dict[str, Any]) -> None:
                body = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def _read_json(self) -> dict[str, Any]:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length > 0 else b"{}"
                return json.loads(raw.decode("utf-8"))

            def _tenant_id_from_query(self, parsed: Any) -> int:
                qs = parse_qs(parsed.query)
                if "tenant_id" in qs and qs["tenant_id"]:
                    return int(qs["tenant_id"][0])
                return 1

            def do_PUT(self) -> None:
                parsed = urlparse(self.path)
                path = parsed.path
                with parent._lock:
                    parent.last_requests.append(("PUT", self.path))
                    if path.startswith("/internal/v1/ingress/acme/"):
                        rest = path.removeprefix("/internal/v1/ingress/acme/")
                        host, token = rest.split("/", 1)
                        body = self._read_json()
                        key_auth = body.get("key_authorization", "")
                        parent.dir_version += 1
                        parent.acme[(host.lower(), token)] = key_auth
                        self._send_json(
                            200,
                            {
                                "hostname": host.lower(),
                                "token": token,
                                "key_authorization": key_auth,
                                "directory_version": parent.dir_version,
                            },
                        )
                        return
                self._send_json(404, {"error": "not_found", "message": "unknown route"})

            def do_POST(self) -> None:
                parsed = urlparse(self.path)
                path = parsed.path
                with parent._lock:
                    parent.last_requests.append(("POST", self.path))
                    if path == "/v1/ingress/certs":
                        body = self._read_json()
                        assert "cert_id" not in body
                        assert not body.get("is_wildcard", False)
                        parent.next_cert_seq += 1
                        cert_id = format_opaque_id_u64(ID_PREFIX_CERT, parent.next_cert_seq)
                        tenant_id = int(body.get("tenant_id") or 1)
                        meta: dict[str, Any] = {
                            "tenant_id": tenant_id,
                            "cert_id": cert_id,
                            "is_wildcard": False,
                            "cert_chain_pem": body["cert_chain_pem"],
                            "created_at_unix_ms": 1700000000000,
                        }
                        if body.get("hostname"):
                            meta["hostname"] = body["hostname"]
                        if body.get("expires_at_unix_ms") is not None:
                            meta["expires_at_unix_ms"] = int(body["expires_at_unix_ms"])
                        parent.certs[(tenant_id, cert_id)] = meta
                        self._send_json(201, meta)
                        return
                    if path == "/internal/v1/ingress/wildcard-certs":
                        body = self._read_json()
                        parent.next_cert_seq += 1
                        cert_id = format_opaque_id_u64(ID_PREFIX_CERT, parent.next_cert_seq)
                        meta = {
                            "tenant_id": 0,
                            "cert_id": cert_id,
                            "is_wildcard": True,
                            "hostname": "*.apps.rvisor.local",
                            "cert_chain_pem": body["cert_chain_pem"],
                            "created_at_unix_ms": 1700000000000,
                        }
                        if body.get("expires_at_unix_ms") is not None:
                            meta["expires_at_unix_ms"] = int(body["expires_at_unix_ms"])
                        parent.certs[(0, cert_id)] = meta
                        self._send_json(201, meta)
                        return
                self._send_json(404, {"error": "not_found", "message": "unknown route"})

            def do_GET(self) -> None:
                parsed = urlparse(self.path)
                path = parsed.path
                with parent._lock:
                    parent.last_requests.append(("GET", self.path))
                    if path.startswith("/internal/v1/ingress/acme/"):
                        rest = path.removeprefix("/internal/v1/ingress/acme/")
                        host, token = rest.split("/", 1)
                        key_auth = parent.acme.get((host.lower(), token))
                        if key_auth is None:
                            self._send_json(
                                404,
                                {
                                    "error": "not_found",
                                    "message": "ACME HTTP-01 challenge not found",
                                    "directory_version": parent.dir_version,
                                },
                            )
                            return
                        self._send_json(
                            200,
                            {
                                "hostname": host.lower(),
                                "token": token,
                                "key_authorization": key_auth,
                                "directory_version": parent.dir_version,
                            },
                        )
                        return
                    if path == "/internal/v1/ingress/wildcard-certs":
                        items = [m for (t, _), m in parent.certs.items() if t == 0]
                        self._send_json(200, {"certificates": items})
                        return
                    if path.startswith("/internal/v1/ingress/wildcard-certs/"):
                        cid = path.removeprefix("/internal/v1/ingress/wildcard-certs/")
                        meta = parent.certs.get((0, cid))
                        if meta is None:
                            self._send_json(
                                404,
                                {"error": "not_found", "message": "certificate not found"},
                            )
                            return
                        self._send_json(200, meta)
                        return
                    if path == "/v1/ingress/certs":
                        tid = self._tenant_id_from_query(parsed)
                        items = [m for (t, _), m in parent.certs.items() if t == tid]
                        self._send_json(200, {"tenant_id": tid, "certificates": items})
                        return
                    if path.startswith("/v1/ingress/certs/"):
                        cid = path.removeprefix("/v1/ingress/certs/")
                        tid = self._tenant_id_from_query(parsed)
                        meta = parent.certs.get((tid, cid))
                        if meta is None:
                            self._send_json(
                                404,
                                {"error": "not_found", "message": "certificate not found"},
                            )
                            return
                        self._send_json(200, meta)
                        return
                self._send_json(404, {"error": "not_found", "message": "unknown route"})

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self._server.server_address[1]
        self.url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def __enter__(self) -> _MockIngressCertsServer:
        self._thread.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5.0)


class IngressCertsSdkTests(unittest.TestCase):
    def test_store_certificate_request_repr_redacts_private_key(self) -> None:
        req = StoreCertificateRequest(
            cert_chain_pem=SAMPLE_CERT_PEM,
            private_key=SAMPLE_KEY_PEM,
            hostname="app.example.com",
        )
        rendered = repr(req)
        self.assertIn("'<redacted>'", rendered)
        self.assertNotIn(SECRET_KEY_SENTINEL, rendered)

    def test_client_validation_rejects_bad_inputs(self) -> None:
        client = Client(url="http://127.0.0.1:1")
        try:
            for bad in (
                "",
                ".",
                "..",
                "a..b",
                "bad/host",
                "bad\\host",
                "bad?host",
                "bad#host",
                "bad host",
                "bad\nhost",
                "host\r\n",
                " host",
            ):
                with self.assertRaises(ValueError):
                    client.set_acme_http01(bad, "tok1", "tok1.auth")
                with self.assertRaises(ValueError):
                    client.set_acme_http01("app.example.com", bad, "tok1.auth")
                with self.assertRaises(ValueError):
                    client.lookup_acme_http01(bad, "tok1")
                with self.assertRaises(ValueError):
                    client.lookup_acme_http01("app.example.com", bad)

            with self.assertRaises(ValueError):
                client.set_acme_http01("app.example.com", "tok1", "   ")
            with self.assertRaises(ValueError):
                client.store_cert("   ", SAMPLE_KEY_PEM)
            with self.assertRaises(ValueError):
                client.store_cert(SAMPLE_CERT_PEM, "  ")
            with self.assertRaises(ValueError):
                client.store_cert(SAMPLE_CERT_PEM, SAMPLE_KEY_PEM, hostname="../evil.com")
            with self.assertRaises(ValueError):
                client.store_cert(SAMPLE_CERT_PEM, SAMPLE_KEY_PEM, tenant_id=0)
            with self.assertRaises(ValueError):
                client.list_certs(tenant_id=-1)
            with self.assertRaises(ValueError):
                client.list_certs(tenant_id=True)  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                client.list_certs(tenant_id=False)  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                client.get_cert("not-a-cert-id")
            good_cid = format_opaque_id_u64(ID_PREFIX_CERT, 1)
            with self.assertRaises(ValueError):
                client.get_cert(good_cid, tenant_id=-1)
            with self.assertRaises(ValueError):
                client.get_cert(good_cid, tenant_id=True)  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                client.get_cert(good_cid, tenant_id=False)  # type: ignore[arg-type]
        finally:
            client.close()

    def test_acme_and_certs_roundtrip_client_and_namespace(self) -> None:
        with _MockIngressCertsServer() as srv:
            with Client(url=srv.url, api_key="rvk_admin") as client:
                # ACME HTTP-01 set + lookup + 404.
                ch = client.set_acme_http01(
                    "py.example.com", "tok_py_1", "tok_py_1.thumb"
                )
                self.assertIsInstance(ch, AcmeChallenge)
                self.assertEqual(ch.hostname, "py.example.com")
                self.assertEqual(ch.token, "tok_py_1")
                self.assertEqual(ch.key_authorization, "tok_py_1.thumb")
                self.assertEqual(ch.directory_version, 1)

                looked = client.lookup_acme_http01(
                    "py.example.com", "tok_py_1"
                )
                self.assertEqual(looked, ch)

                with self.assertRaises(NotFoundError):
                    client.lookup_acme_http01("py.example.com", "missing_tok")

                # Store cert via keyword args and via StoreCertificateRequest (server-assigned cert-* ID).
                meta1 = client.store_cert(
                    SAMPLE_CERT_PEM,
                    SAMPLE_KEY_PEM,
                    hostname="py.example.com",
                    expires_at_unix_ms=1900000000000,
                )
                self.assertIsInstance(meta1, CertificateMetadata)
                self.assertTrue(meta1.cert_id.startswith("cert-"))
                self.assertEqual(meta1.tenant_id, 1)
                self.assertEqual(meta1.hostname, "py.example.com")
                self.assertFalse(meta1.is_wildcard)
                self.assertNotIn(SECRET_KEY_SENTINEL, repr(meta1))

                req = StoreCertificateRequest(
                    cert_chain_pem=SAMPLE_CERT_PEM,
                    private_key=SAMPLE_KEY_PEM,
                    tenant_id=7,
                )
                meta2 = client.store_cert(req)
                self.assertTrue(meta2.cert_id.startswith("cert-"))
                self.assertEqual(meta2.tenant_id, 7)

                # List and get certs.
                listed_default = client.list_certs()
                self.assertIsInstance(listed_default, CertificateList)
                self.assertEqual(listed_default.tenant_id, 1)
                self.assertEqual([c.cert_id for c in listed_default.certificates], [meta1.cert_id])

                listed_t7 = client.list_certs(tenant_id=7)
                self.assertEqual(listed_t7.tenant_id, 7)
                self.assertEqual([c.cert_id for c in listed_t7.certificates], [meta2.cert_id])

                got = client.get_cert(meta1.cert_id)
                self.assertEqual(got.cert_id, meta1.cert_id)
                self.assertEqual(got.hostname, "py.example.com")

                got_t7 = client.get_cert(meta2.cert_id, tenant_id=7)
                self.assertEqual(got_t7.tenant_id, 7)

                # Store platform wildcard cert (stored under tenant_id=0) on /internal/v1/ingress/wildcard-certs.
                meta_wc = client.store_cert(
                    SAMPLE_CERT_PEM,
                    SAMPLE_KEY_PEM,
                    is_wildcard=True,
                )
                self.assertTrue(meta_wc.cert_id.startswith("cert-"))
                self.assertEqual(meta_wc.tenant_id, 0)
                self.assertTrue(meta_wc.is_wildcard)
                self.assertIn(("POST", "/internal/v1/ingress/wildcard-certs"), srv.last_requests)

                listed_wc = client.list_wildcard_certs()
                self.assertEqual(listed_wc.tenant_id, 0)
                self.assertEqual([c.cert_id for c in listed_wc.certificates], [meta_wc.cert_id])
                self.assertIn(("GET", "/internal/v1/ingress/wildcard-certs"), srv.last_requests)

                got_wc = client.get_wildcard_cert(meta_wc.cert_id)
                self.assertEqual(got_wc.cert_id, meta_wc.cert_id)
                self.assertEqual(got_wc.tenant_id, 0)
                self.assertTrue(got_wc.is_wildcard)
                self.assertIn(("GET", f"/internal/v1/ingress/wildcard-certs/{meta_wc.cert_id}"), srv.last_requests)

                with self.assertRaises(NotFoundError):
                    client.get_cert(format_opaque_id_u64(ID_PREFIX_CERT, 9999))


if __name__ == "__main__":
    unittest.main()
