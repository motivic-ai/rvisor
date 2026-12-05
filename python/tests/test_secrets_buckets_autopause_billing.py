"""Tests for Wave 2B Secrets (#2896), CloudBucketMount (#2898), Auto-Pause/Resume (#2891), and Billing (#2903)."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
from typing import Any, Callable
import unittest

import rvisor
from rvisor import (
    Billing,
    BillingDebitEntry,
    BillingUsageSummary,
    Client,
    CloudBucketMount,
    Sandbox,
    Secret,
    SecretMount,
)
from rvisor.buckets import BucketMountMode, BucketProvider
from rvisor.errors import SandboxNotRunningError
from rvisor.secrets import PutSecretRequest, SecretMountMode, SecretSubstitutionScope


class _MockServer:
    def __init__(
        self,
        handler_fn: Callable[[str, str, dict[str, Any] | None], tuple[int, dict[str, Any]]],
    ) -> None:
        self.requests: list[tuple[str, str, dict[str, Any] | None]] = []
        self._lock = threading.Lock()
        parent = self

        class _Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length", "0") or "0")
                raw = self.rfile.read(length) if length > 0 else b""
                body = json.loads(raw.decode("utf-8")) if raw else None
                with parent._lock:
                    parent.requests.append((self.command, self.path, body))
                status, resp_obj = handler_fn(self.command, self.path, body)
                encoded = json.dumps(resp_obj).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(encoded)

            do_GET = _handle
            do_POST = _handle
            do_PUT = _handle
            do_DELETE = _handle

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    @property
    def url(self) -> str:
        host, port = self._server.server_address
        return f"http://{host}:{port}"

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5.0)

    def __enter__(self) -> _MockServer:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()


class TestExportsAndRedaction(unittest.TestCase):
    def test_top_level_exports_and_all_limit(self) -> None:
        self.assertLessEqual(len(rvisor.__all__), 32)
        for attr in (
            "Secret",
            "SecretMount",
            "CloudBucketMount",
            "BillingUsageSummary",
            "BillingDebitEntry",
            "Billing",
        ):
            self.assertTrue(hasattr(rvisor, attr), f"missing rvisor.{attr}")

    def test_secret_value_redacted_in_repr(self) -> None:
        raw = "sk-super-secret-987654321"
        req = PutSecretRequest(value=raw, description="prod", allowed_hosts=("api.openai.com",))
        self.assertIn("[REDACTED]", repr(req))
        self.assertNotIn(raw, repr(req))

        sec = Secret("OPENAI_API_KEY", value=raw)
        self.assertIn("[REDACTED]", repr(sec))
        self.assertNotIn(raw, repr(sec))


class TestSecretsAndValidation(unittest.TestCase):
    def test_secret_validation(self) -> None:
        for bad_name in ("", ".", "..", "a..b", "a/b", "has space", "a" * 129):
            with self.assertRaises(ValueError):
                Secret.egress(bad_name, ["api.openai.com"])

        with self.assertRaises(ValueError):
            Secret.egress("OPENAI_API_KEY", [])

        with self.assertRaises(ValueError):
            Secret.egress("OPENAI_API_KEY", ["bad host"])

        with self.assertRaises(ValueError):
            PutSecretRequest(value="")

        mount = Secret.egress(
            "OPENAI_API_KEY",
            ["api.openai.com"],
            placeholder="__OPENAI__",
            scope=SecretSubstitutionScope.HEADERS_AND_BODY,
            env_var="OPENAI_API_KEY",
        )
        wire = mount.to_dict()
        self.assertEqual(wire["mode"], "egress")
        self.assertEqual(wire["scope"], "headers_and_body")
        self.assertEqual(SecretMount.from_dict(wire), mount)

        env_mount = Secret.env("DB_PASS", "DATABASE_PASSWORD")
        self.assertEqual(env_mount.mode, SecretMountMode.ENV)
        self.assertEqual(env_mount.to_dict(), {"name": "DB_PASS", "mode": "env", "env_var": "DATABASE_PASSWORD"})

    def test_secrets_crud_http_and_rfc3986_query(self) -> None:
        def handle(method: str, path: str, body: dict[str, Any] | None) -> tuple[int, dict[str, Any]]:
            if method == "PUT" and path == "/v1/secrets/OPENAI_API_KEY":
                assert body is not None
                self.assertEqual(body["value"], "sk-secret")
                return 200, {
                    "name": "OPENAI_API_KEY",
                    "version": 1,
                    "description": "prod",
                    "allowed_hosts": ["api.openai.com"],
                    "created_unix_ms": 1000,
                    "updated_unix_ms": 1000,
                }
            if method == "GET" and path == "/v1/secrets/OPENAI_API_KEY":
                return 200, {
                    "name": "OPENAI_API_KEY",
                    "version": 1,
                    "description": "prod",
                    "allowed_hosts": ["api.openai.com"],
                    "created_unix_ms": 1000,
                    "updated_unix_ms": 1000,
                }
            if method == "GET" and path == "/v1/secrets?cursor=a%2Fb%20c&limit=10":
                return 200, {
                    "items": [
                        {
                            "name": "OPENAI_API_KEY",
                            "version": 1,
                            "created_unix_ms": 1000,
                            "updated_unix_ms": 1000,
                        }
                    ],
                    "next_cursor": "next-2",
                }
            if method == "DELETE" and path == "/v1/secrets/OPENAI_API_KEY":
                return 200, {"deleted": True, "id": "OPENAI_API_KEY"}
            return 404, {"error": "not_found", "message": f"unexpected {method} {path}"}

        with _MockServer(handle) as srv, Client(srv.url, keep_alive=False) as client:
            meta = Secret.put(
                "OPENAI_API_KEY",
                "sk-secret",
                description="prod",
                allowed_hosts=["api.openai.com"],
                client=client,
            )
            self.assertEqual(meta.name, "OPENAI_API_KEY")
            self.assertEqual(meta.version, 1)

            got = Secret.get("OPENAI_API_KEY", client=client)
            self.assertEqual(got, meta)

            listed = Secret.list(cursor="a/b c", limit=10, client=client)
            self.assertEqual(len(listed.items), 1)
            self.assertEqual(listed.next_cursor, "next-2")

            deleted = Secret.delete("OPENAI_API_KEY", client=client)
            self.assertTrue(deleted.deleted)
            self.assertEqual(deleted.id, "OPENAI_API_KEY")


class TestCloudBucketMount(unittest.TestCase):
    def test_builders_and_validation(self) -> None:
        m = CloudBucketMount.s3(
            "datasets",
            "/mnt/data",
            prefix="v1/train",
            mode=BucketMountMode.RO,
            endpoint="https://s3.us-east-1.amazonaws.com",
            region="us-east-1",
            credentials_secret="AWS_CREDS",
        )
        wire = m.to_dict()
        self.assertEqual(wire["provider"], "s3")
        self.assertEqual(wire["mode"], "ro")
        self.assertEqual(CloudBucketMount.from_dict(wire), m)

        self.assertEqual(CloudBucketMount.r2("b", "/mnt/r2", mode="rw").provider, BucketProvider.R2)
        self.assertEqual(CloudBucketMount.gcs("b", "/mnt/gcs").provider, BucketProvider.GCS)

        for bad in (
            lambda: CloudBucketMount.s3("", "/mnt/data"),
            lambda: CloudBucketMount.s3("bad bucket", "/mnt/data"),
            lambda: CloudBucketMount.s3("b", "relative/path"),
            lambda: CloudBucketMount.s3("b", "/mnt/../etc"),
            lambda: CloudBucketMount.s3("b", "/mnt/\x00bad"),
            lambda: CloudBucketMount.s3("b", "/mnt/ok", endpoint="   "),
            lambda: CloudBucketMount.s3("b", "/mnt/ok", region=""),
            lambda: CloudBucketMount.s3("b", "/mnt/ok", credentials_secret="   "),
            lambda: CloudBucketMount.s3("b", "/mnt/ok", credentials_secret="../evil"),
        ):
            with self.assertRaises(ValueError):
                bad()


class TestAutoPauseAndAutoResume(unittest.TestCase):
    def test_sandbox_create_wave2b_wire_payload(self) -> None:
        jid = "job-0000000000000010"

        def handle(method: str, path: str, body: dict[str, Any] | None) -> tuple[int, dict[str, Any]]:
            self.assertEqual(method, "POST")
            self.assertEqual(path, "/v1/sandboxes")
            assert body is not None
            self.assertEqual(body["idle_timeout_ms"], 300_000)
            self.assertIs(body["auto_pause"], True)
            self.assertIs(body["auto_resume"], True)
            self.assertEqual(body["egress_secrets"][0]["mode"], "egress")
            self.assertEqual(body["env_secrets"], ["DB_PASS", "EXTRA_KEY"])
            self.assertEqual(body["bucket_mounts"][0]["provider"], "s3")
            return 201, {
                "job_id": jid,
                "state": "running",
                "idle_timeout_ms": 300_000,
                "auto_pause": True,
                "auto_resume": True,
            }

        with _MockServer(handle) as srv, Client(srv.url, keep_alive=False) as client:
            sb = Sandbox.create(
                image="python:3.12-slim",
                idle_timeout=300.0,
                auto_pause=True,
                auto_resume=True,
                egress_secrets=[Secret.egress("OPENAI_API_KEY", ["api.openai.com"])],
                env_secrets=["DB_PASS", Secret.env("EXTRA_KEY")],
                bucket_mounts=[CloudBucketMount.s3("datasets", "/mnt/data", mode="ro")],
                client=client,
            )
            self.assertEqual(sb.id, jid)
            self.assertEqual(sb.idle_timeout_ms, 300_000)
            self.assertIs(sb.auto_pause, True)
            self.assertIs(sb.auto_resume, True)

            with self.assertRaises(ValueError):
                Sandbox.create(
                    image="python:3.12-slim",
                    idle_timeout=10.0,
                    idle_timeout_ms=10_000,
                    client=client,
                )

            with self.assertRaisesRegex(ValueError, "env_var"):
                Sandbox.create(
                    image="python:3.12-slim",
                    env_secrets=[Secret.env("DB_PASS", "DATABASE_PASSWORD")],
                    client=client,
                )

            with self.assertRaisesRegex(ValueError, "mode='env'"):
                Sandbox.create(
                    image="python:3.12-slim",
                    env_secrets=[Secret.egress("OPENAI_API_KEY", ["api.openai.com"])],
                    client=client,
                )

    def test_transparent_single_shot_auto_resume(self) -> None:
        jid = "job-0000000000000020"
        state = {"exec_calls": 0, "resume_calls": 0}

        def handle(method: str, path: str, body: dict[str, Any] | None) -> tuple[int, dict[str, Any]]:
            if method == "GET" and path == f"/v1/sandboxes/{jid}":
                return 200, {"job_id": jid, "state": "stopped", "auto_resume": True}
            if method == "POST" and path == f"/v1/sandboxes/{jid}/resume":
                state["resume_calls"] += 1
                return 200, {"job_id": jid, "state": "running", "auto_resume": True}
            if method == "POST" and path == f"/v1/sandboxes/{jid}/exec":
                state["exec_calls"] += 1
                if state["exec_calls"] == 1:
                    return 409, {"error": "sandbox_stopped", "message": "sandbox paused"}
                if state["exec_calls"] == 2:
                    return 200, {
                        "exit_code": 0,
                        "stdout": "hello\n",
                        "stderr": "",
                        "timed_out": False,
                        "duration_ms": 5,
                    }
                return 409, {"error": "sandbox_paused", "message": "still paused"}
            return 404, {"error": "not_found", "message": f"unexpected {method} {path}"}

        with _MockServer(handle) as srv, Client(srv.url, keep_alive=False) as client:
            # 1. from_id resumes once when server reports stopped
            sb = Sandbox.from_id(jid, auto_resume=True, client=client)
            self.assertEqual(sb.state, "running")
            self.assertEqual(state["resume_calls"], 1)

            # 2. exec hits 409 once -> resumes once -> retries exec once -> succeeds
            res = sb.exec("echo", "hello")
            self.assertEqual(res.exit_code, 0)
            self.assertEqual(res.stdout, "hello\n")
            self.assertEqual(state["resume_calls"], 2)

            # 3. Single-shot guarantee: if retried exec also returns 409, raises without looping
            with self.assertRaises(SandboxNotRunningError):
                sb.exec("echo", "still-paused")
            self.assertEqual(state["resume_calls"], 3)

            # 4. ensure_running resumes once when server reports stopped
            info = sb.ensure_running()
            self.assertEqual(info.state, "running")
            self.assertEqual(state["resume_calls"], 4)


class TestBilling(unittest.TestCase):
    def test_billing_usage_and_ledger_and_range_validation(self) -> None:
        def handle(method: str, path: str, body: dict[str, Any] | None) -> tuple[int, dict[str, Any]]:
            if method == "GET" and path == "/v1/billing/usage?start_unix_ms=100&end_unix_ms=200":
                return 200, {
                    "tenant_id": "ws-1",
                    "period_start_unix_ms": 100,
                    "period_end_unix_ms": 200,
                    "cpu_ms": 500,
                    "memory_mib_ms": 1024,
                    "gpu_ms": 0,
                    "egress_bytes": 2048,
                    "storage_gib_hours": 1.5,
                    "total_cost_micros": 9000,
                    "credit_balance_micros": 50_000,
                }
            if (
                method == "GET"
                and path == "/v1/billing/ledger?cursor=c%2F1%20x&limit=25&start_unix_ms=100&end_unix_ms=200"
            ):
                return 200, {
                    "items": [
                        {
                            "id": "deb-1",
                            "job_id": "job-0000000000000001",
                            "resource": "cpu",
                            "quantity": 10.0,
                            "unit": "vcpu-s",
                            "amount_micros": 100,
                            "timestamp_unix_ms": 150,
                        }
                    ],
                    "next_cursor": "c2",
                }
            return 404, {"error": "not_found", "message": f"unexpected {method} {path}"}

        with _MockServer(handle) as srv, Client(srv.url, keep_alive=False) as client:
            usage = Billing.usage(start_unix_ms=100, end_unix_ms=200, client=client)
            self.assertIsInstance(usage, BillingUsageSummary)
            self.assertEqual(usage.tenant_id, "ws-1")
            self.assertEqual(usage.total_cost_micros, 9000)
            self.assertEqual(usage.credit_balance_micros, 50_000)

            ledger = Billing.ledger(
                cursor="c/1 x",
                limit=25,
                start_unix_ms=100,
                end_unix_ms=200,
                client=client,
            )
            self.assertEqual(len(ledger.items), 1)
            self.assertIsInstance(ledger.items[0], BillingDebitEntry)
            self.assertEqual(ledger.items[0].id, "deb-1")
            self.assertEqual(ledger.next_cursor, "c2")

            with self.assertRaises(ValueError):
                client.billing_usage(start_unix_ms=201, end_unix_ms=200)
            with self.assertRaises(ValueError):
                client.billing_ledger(start_unix_ms=201, end_unix_ms=200)


if __name__ == "__main__":
    unittest.main()
