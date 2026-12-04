"""Unit tests for Issue #689 Phase 2 Python SDK surfaces:
1. Monotonic `vN` binary version (`GET /v1/version` + outbound `X-Rvisor-Binary-Version`).
2. Canonical `#794` scheduling constraints (`SchedulingConstraints`, `GpuConstraint`,
   `Client.create_sandbox`, `Sandbox.create`, validation, and RVRP->HTTP fallback).
3. Direct interactive attach tickets (`Client.issue_attach_ticket`, `Sandbox.issue_attach_ticket`).
"""

from __future__ import annotations

import http.server
import json
import threading
import unittest
from typing import Any

import rvisor
from rvisor import Client, Sandbox
from rvisor.admin import AdminClient, TransportError
from rvisor.errors import UnsupportedOperationError
from rvisor.types import (
    AttachTargetKind,
    AttachTicket,
    AttachTicketKind,
    BINARY_VERSION,
    BINARY_VERSION_TAG,
    GpuConstraint,
    GuestArch,
    GuestOs,
    SchedulingConstraints,
    VERSION_ENDPOINT_PATH,
    VersionInfo,
    X_RVISOR_BINARY_VERSION_HEADER,
)


class _MockApiServer:
    def __init__(self, handler_fn: Any) -> None:
        self.recorded: list[dict[str, Any]] = []
        outer = self

        class _Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:
                return

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length") or "0")
                raw_body = self.rfile.read(length) if length > 0 else b""
                rec = {
                    "method": self.command,
                    "path": self.path,
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                    "body": raw_body.decode("utf-8", errors="replace"),
                }
                outer.recorded.append(rec)
                status, ctype, extra_hdrs, resp_body = handler_fn(rec)
                body_bytes = resp_body.encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body_bytes)))
                self.send_header("Connection", "close")
                for k, v in extra_hdrs.items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(body_bytes)

            def do_GET(self) -> None:
                self._handle()

            def do_POST(self) -> None:
                self._handle()

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        host, port = self._server.server_address
        self.url = f"http://{host}:{port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    def __enter__(self) -> _MockApiServer:
        return self

    def __exit__(self, *args: Any) -> None:
        self.close()


class Phase2VersionTests(unittest.TestCase):
    def test_version_constants_and_json_endpoint(self) -> None:
        self.assertEqual(BINARY_VERSION, 1)
        self.assertEqual(BINARY_VERSION_TAG, "v1")
        self.assertEqual(X_RVISOR_BINARY_VERSION_HEADER, "X-Rvisor-Binary-Version")
        self.assertEqual(VERSION_ENDPOINT_PATH, "/internal/v1/version")
        self.assertEqual(BINARY_VERSION_TAG, "v1")

        def handler(rec: dict[str, Any]) -> tuple[int, str, dict[str, str], str]:
            if rec["method"] == "GET" and rec["path"] == "/internal/v1/version":
                return (
                    200,
                    "application/json",
                    {X_RVISOR_BINARY_VERSION_HEADER: "v1"},
                    json.dumps(
                        {
                            "binary_version": 1,
                            "binary_version_tag": "v1",
                            "protocol_version": 1,
                            "record_version": 2,
                        }
                    ),
                )
            return (404, "application/json", {}, json.dumps({"error": "not_found"}))

        with _MockApiServer(handler) as srv:
            with AdminClient(srv.url, keep_alive=False) as client:
                info = client.version()
                self.assertIsInstance(info, VersionInfo)
                self.assertEqual(info.binary_version, 1)
                self.assertEqual(info.binary_version_tag, "v1")
                self.assertEqual(info.protocol_version, 1)
                self.assertEqual(info.record_version, 2)
                self.assertEqual(info.header_tag, "v1")

            self.assertEqual(len(srv.recorded), 1)
            self.assertEqual(srv.recorded[0]["headers"].get("x-rvisor-binary-version"), "v1")

    def test_version_plaintext_fallback_and_rejection(self) -> None:
        with _MockApiServer(
            lambda _rec: (200, "text/plain; charset=utf-8", {"X-Rvisor-Binary-Version": "v3"}, "v3\n")
        ) as srv:
            with AdminClient(srv.url, keep_alive=False) as client:
                info = client.version()
                self.assertEqual(info.binary_version, 3)
                self.assertEqual(info.binary_version_tag, "v3")
                self.assertIsNone(info.protocol_version)
                self.assertEqual(info.header_tag, "v3")

        with _MockApiServer(
            lambda _rec: (200, "text/plain; charset=utf-8", {}, "not-a-version\n")
        ) as srv:
            with AdminClient(srv.url, keep_alive=False) as client:
                with self.assertRaises(TransportError):
                    client.version()


class Phase2SchedulingConstraintsTests(unittest.TestCase):
    def test_defaults_and_full_payload_serialization(self) -> None:
        default_c = SchedulingConstraints()
        default_c.validate()
        self.assertEqual(
            default_c.to_payload_fields(),
            {"os": "linux", "vcpus": 0.125, "ram_mib": 256, "disk_mib": 10240},
        )

        full = SchedulingConstraints(
            arch=GuestArch.AARCH64,
            os=GuestOs.LINUX,
            cpu_caps=("neon", "sve2"),
            cpu_perf=1.5,
            cpu_class="graviton4",
            gpu=GpuConstraint(kind="h100", count=2),
            region="us-west",
            vcpus=0.25,
            vcpus_limit=1.5,
            ram_mib=512,
            ram_mib_limit=2048,
            disk_mib=20480,
            sensitive=False,
        )
        self.assertEqual(
            full.to_payload_fields(),
            {
                "arch": "aarch64",
                "os": "linux",
                "cpu_caps": ["neon", "sve2"],
                "cpu_perf": 1.5,
                "cpu_class": "graviton4",
                "gpu": {"kind": "h100", "count": 2},
                "region": "us-west",
                "vcpus": 0.25,
                "vcpus_limit": 1.5,
                "ram_mib": 512,
                "ram_mib_limit": 2048,
                "disk_mib": 20480,
            },
        )

    def test_validation_rules(self) -> None:
        # Sensitive fixed is valid.
        SchedulingConstraints(vcpus=0.5, ram_mib=512, sensitive=True).validate()

        # Sensitive + burst (vcpus or ram) must fail.
        with self.assertRaises(ValueError):
            SchedulingConstraints(vcpus=0.25, vcpus_limit=1.0, sensitive=True).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(ram_mib=256, ram_mib_limit=512, sensitive=True).validate()

        # Resource bounds.
        with self.assertRaises(ValueError):
            SchedulingConstraints(vcpus=0.05).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(vcpus=float("nan")).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(vcpus=1.0, vcpus_limit=0.5).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(ram_mib=128).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(ram_mib=512, ram_mib_limit=256).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(disk_mib=1024).validate()

        # Placement/CPU/GPU validation.
        with self.assertRaises(ValueError):
            SchedulingConstraints(arch="arm64").validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(os="windows").validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(region="US_WEST").validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(region="-us-west").validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(cpu_caps=["avx2", "avx2"]).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(cpu_caps="avx2").validate()  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            SchedulingConstraints(cpu_perf=0.0).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(cpu_class="bad class!").validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(gpu=GpuConstraint(kind="", count=1)).validate()
        with self.assertRaises(ValueError):
            SchedulingConstraints(gpu=GpuConstraint(kind="h100", count=0)).validate()

    def test_create_sandbox_constraints_and_rvrp_fallback(self) -> None:
        def handler(rec: dict[str, Any]) -> tuple[int, str, dict[str, str], str]:
            if rec["method"] == "POST" and rec["path"].startswith("/v1/sandboxes"):
                return (
                    201,
                    "application/json",
                    {X_RVISOR_BINARY_VERSION_HEADER: "v1"},
                    json.dumps({"job_id": "job-000000000000000b", "state": "pending", "tier": "on-demand"}),
                )
            return (404, "application/json", {}, json.dumps({"error": "not_found"}))

        with _MockApiServer(handler) as srv:
            # Dead RVRP port ensures constrained creates bypass RVRP and use HTTP.
            with Client(srv.url, rpc_url="rvrp://127.0.0.1:1", keep_alive=False) as client:
                info = client.create_sandbox(
                    region="eu-west",
                    arch="x86_64",
                    cpu_caps=["avx2"],
                    vcpus=0.5,
                    vcpus_limit=2.0,
                    ram_mib=512,
                    ram_mib_limit=1024,
                    disk_mib=10240,
                    wait=False,
                )
                self.assertEqual(info.job_id, "job-000000000000000b")

                # High-level Sandbox.create forwarding constraints object.
                sb = Sandbox.create(
                    constraints=SchedulingConstraints(
                        region="us-east",
                        vcpus=1.0,
                        ram_mib=1024,
                        sensitive=True,
                    ),
                    wait=False,
                    client=client,
                )
                self.assertEqual(sb.id, "job-000000000000000b")

                # Conflicts rejected client-side.
                with self.assertRaises(ValueError):
                    client.create_sandbox(
                        constraints=SchedulingConstraints(region="us-west"),
                        region="eu-west",
                    )
                with self.assertRaises(TypeError):
                    client.create_sandbox(cpu_millis=1000, region="us-west")  # type: ignore[call-arg]
                with self.assertRaises(TypeError):
                    client.create_sandbox(memory_mib=512, vcpus=0.5)  # type: ignore[call-arg]

            self.assertEqual(len(srv.recorded), 2)
            for rec in srv.recorded:
                self.assertEqual(rec["headers"].get("x-rvisor-binary-version"), "v1")
            body0 = json.loads(srv.recorded[0]["body"])
            self.assertEqual(body0["region"], "eu-west")
            self.assertEqual(body0["arch"], "x86_64")
            self.assertEqual(body0["cpu_caps"], ["avx2"])
            self.assertEqual(body0["vcpus"], 0.5)
            self.assertEqual(body0["vcpus_limit"], 2.0)
            self.assertEqual(body0["ram_mib"], 512)
            self.assertEqual(body0["ram_mib_limit"], 1024)
            self.assertNotIn("cpu_millis", body0)
            self.assertNotIn("memory_mib", body0)

            body1 = json.loads(srv.recorded[1]["body"])
            self.assertEqual(body1["region"], "us-east")
            self.assertEqual(body1["sensitive"], True)
            self.assertNotIn("vcpus_limit", body1)


class Phase2AttachTicketTests(unittest.TestCase):
    def test_issue_attach_ticket_client_and_sandbox(self) -> None:
        def handler(rec: dict[str, Any]) -> tuple[int, str, dict[str, str], str]:
            if rec["method"] == "POST" and rec["path"] == "/v1/sandboxes/job-000000000000001a/attach-ticket":
                body = json.loads(rec["body"])
                kind = body.get("kind", "pty")
                target_kind = "edge" if kind == "exec" else "worker"
                return (
                    200,
                    "application/json",
                    {X_RVISOR_BINARY_VERSION_HEADER: "v1"},
                    json.dumps(
                        {
                            "ticket": f"ed25519.{kind}.sig",
                            "target_addr": "10.0.0.9:7443",
                            "target_kind": target_kind,
                            "session_id": "0123456789abcdef0123456789abcdef",
                            "expires_at_unix_ms": 1700000030000,
                            "fallback_attach_url": "/v1/sandboxes/job-000000000000001a/attach",
                        }
                    ),
                )
            if rec["method"] == "POST" and rec["path"] == "/v1/sandboxes/job-0000000000000033/attach-ticket":
                return (
                    501,
                    "application/json",
                    {X_RVISOR_BINARY_VERSION_HEADER: "v1"},
                    json.dumps(
                        {
                            "error": "attach_tickets_disabled",
                            "message": "not configured",
                        }
                    ),
                )
            if rec["method"] == "POST" and rec["path"].startswith("/v1/sandboxes"):
                return (
                    201,
                    "application/json",
                    {X_RVISOR_BINARY_VERSION_HEADER: "v1"},
                    json.dumps({"job_id": "job-000000000000001a", "state": "running"}),
                )
            return (404, "application/json", {}, json.dumps({"error": "not_found"}))

        with _MockApiServer(handler) as srv:
            with Client(srv.url, keep_alive=False) as client:
                ticket = client.issue_attach_ticket(
                    "job-000000000000001a",
                    kind=AttachTicketKind.EXEC,
                    offset=128,
                    kill_on_close=True,
                )
                self.assertIsInstance(ticket, AttachTicket)
                self.assertEqual(ticket.ticket, "ed25519.exec.sig")
                self.assertEqual(ticket.target_kind, AttachTargetKind.EDGE)
                self.assertEqual(ticket.target_addr, "10.0.0.9:7443")
                self.assertEqual(ticket.session_id, "0123456789abcdef0123456789abcdef")
                self.assertEqual(ticket.expires_at_unix_ms, 1700000030000)
                self.assertEqual(ticket.fallback_attach_url, "/v1/sandboxes/job-000000000000001a/attach")
                rendered = repr(ticket)
                self.assertNotIn("ed25519.exec.sig", rendered)
                self.assertIn("[REDACTED]", rendered)
                with self.assertRaises(ValueError):
                    VersionInfo.from_text("v\u00b2")

                sb = Sandbox.create(wait=False, client=client)
                sb_ticket = sb.issue_attach_ticket(kind="pty", offset=0, kill_on_close=False)
                self.assertEqual(sb_ticket.target_kind, AttachTargetKind.WORKER)
                self.assertEqual(sb_ticket.ticket, "ed25519.pty.sig")

                with self.assertRaises(UnsupportedOperationError):
                    client.issue_attach_ticket("job-0000000000000033")

                with self.assertRaises(ValueError):
                    client.issue_attach_ticket("job-000000000000001a", kind="bogus")
                with self.assertRaises(ValueError):
                    client.issue_attach_ticket("job-000000000000001a", offset=-1)

            req0 = json.loads(srv.recorded[0]["body"])
            self.assertEqual(req0, {"kind": "exec", "offset": 128, "kill_on_close": True})
            self.assertEqual(srv.recorded[0]["headers"].get("x-rvisor-binary-version"), "v1")


if __name__ == "__main__":
    unittest.main()
