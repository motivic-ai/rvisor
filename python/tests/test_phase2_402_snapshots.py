"""Unit tests for Issue #402 Phase 2 Python SDK snapshot lifecycle surfaces:
1. `SandboxInfo.last_snapshot` and `Sandbox.last_snapshot` parsing from `GET /v1/sandboxes/<id>`,
   `GET /v1/sandboxes`, and plain-text `key=value` responses.
2. `Client.delete_snapshot(manifest_digest, *, tenant_id=None)` (`DELETE /v1/snapshots/<hex64>`),
   including JSON + plain-text responses, `404 snapshot_not_found`, and strict client-side digest
   validation without hitting the network.
3. Resuming a stopped sandbox without an explicit `manifest_digest` (`Client.resume_sandbox`,
   `Client.create_sandbox(mode="resume", ...)`, and `Sandbox.resume(job_id)`).
"""

from __future__ import annotations

import http.server
import json
import threading
import unittest
from typing import Any

import rvisor
from rvisor import (
    ApiDeletedSnapshot,
    Client,
    CreateMode,
    NotFoundError,
    Sandbox,
    SandboxInfo,
)
from rvisor.registry import DeleteSnapshotResponse as RegistryDeleteSnapshotResponse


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
                status, ctype, resp_body = handler_fn(rec)
                body_bytes = resp_body.encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body_bytes)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body_bytes)

            def do_GET(self) -> None:
                self._handle()

            def do_POST(self) -> None:
                self._handle()

            def do_DELETE(self) -> None:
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


class Phase2ApiSnapshotsTests(unittest.TestCase):
    def test_exports_and_no_registry_name_collision(self) -> None:
        self.assertIn("ApiDeletedSnapshot", rvisor.__all__)
        self.assertIs(rvisor.ApiDeletedSnapshot, ApiDeletedSnapshot)
        self.assertIsNot(ApiDeletedSnapshot, RegistryDeleteSnapshotResponse)

    def test_last_snapshot_parsing_get_list_and_kv(self) -> None:
        snap_hex = "aa" * 32
        snap_upper = "BB" * 32
        snap_lower = "bb" * 32

        def handler(rec: dict[str, Any]) -> tuple[int, str, str]:
            if rec["method"] == "GET" and rec["path"] == "/v1/sandboxes/job-0000000000000001":
                return (
                    200,
                    "application/json",
                    json.dumps(
                        {
                            "job_id": "job-0000000000000001",
                            "state": "stopped",
                            "last_snapshot": snap_hex,
                        }
                    ),
                )
            if rec["method"] == "GET" and rec["path"] == "/v1/sandboxes/job-0000000000000002":
                return (
                    200,
                    "application/json",
                    json.dumps({"job_id": "job-0000000000000002", "state": "running"}),
                )
            if rec["method"] == "GET" and rec["path"] == "/v1/sandboxes/job-0000000000000003":
                return (
                    200,
                    "text/plain",
                    f"job_id=job-0000000000000003\nstate=stopped\nlast_snapshot={snap_upper}\n",
                )
            if rec["method"] == "GET" and rec["path"] == "/v1/sandboxes":
                return (
                    200,
                    "application/json",
                    json.dumps(
                        {
                            "sandboxes": [
                                {
                                    "job_id": "job-0000000000000001",
                                    "state": "stopped",
                                    "last_snapshot": snap_hex,
                                },
                                {
                                    "job_id": "job-0000000000000002",
                                    "state": "running",
                                    "last_snapshot": None,
                                },
                            ]
                        }
                    ),
                )
            return (404, "application/json", json.dumps({"error": "not_found"}))

        with _MockApiServer(handler) as srv:
            with Client(srv.url, keep_alive=False) as client:
                stopped = client.get_sandbox("job-0000000000000001")
                self.assertEqual(stopped.state, "stopped")
                self.assertEqual(stopped.last_snapshot, snap_hex)
                stopped_dict = stopped.to_dict()
                self.assertEqual(stopped_dict["last_snapshot"], snap_hex)
                self.assertEqual(SandboxInfo.from_dict(stopped_dict), stopped)

                running = client.get_sandbox("job-0000000000000002")
                self.assertIsNone(running.last_snapshot)
                self.assertNotIn("last_snapshot", running.to_dict())
                self.assertEqual(SandboxInfo.from_dict(running.to_dict()), running)

                kv_stopped = client.get_sandbox("job-0000000000000003")
                self.assertEqual(kv_stopped.last_snapshot, snap_lower)

                listed = client.list_sandboxes()
                self.assertEqual(len(listed), 2)
                self.assertEqual(listed[0].last_snapshot, snap_hex)
                self.assertIsNone(listed[1].last_snapshot)

                sb = Sandbox.from_id("job-0000000000000001", client=client)
                self.assertEqual(sb.last_snapshot, snap_hex)

        with self.assertRaises(ValueError):
            SandboxInfo.from_dict(
                {"job_id": "job-0000000000000009", "state": "stopped", "last_snapshot": "not-hex"}
            )
        with self.assertRaises(ValueError):
            SandboxInfo.from_dict({"job_id": "job-0000000000000009", "state": "stopped", "last_snapshot": 123})

    def test_delete_snapshot_success_tenant_id_plain_text_and_404(self) -> None:
        digest_a = "aa" * 32
        digest_b = "bb" * 32
        digest_c = "cc" * 32
        digest_missing = "dd" * 32

        def handler(rec: dict[str, Any]) -> tuple[int, str, str]:
            if rec["method"] != "DELETE":
                return (405, "application/json", json.dumps({"error": "method_not_allowed"}))
            if rec["path"] == f"/v1/snapshots/{digest_a}":
                return (
                    200,
                    "application/json",
                    json.dumps({"deleted": True, "manifest_digest": digest_a}),
                )
            if rec["path"] == f"/v1/snapshots/{digest_b}?tenant_id=42":
                return (
                    200,
                    "application/json",
                    json.dumps({"deleted": True, "manifest_digest": digest_b}),
                )
            if rec["path"] == f"/v1/snapshots/{digest_c}":
                return (200, "text/plain", f"deleted {digest_c}\n")
            if rec["path"] == f"/v1/snapshots/{digest_missing}":
                return (
                    404,
                    "application/json",
                    json.dumps(
                        {
                            "error": "snapshot_not_found",
                            "message": f"snapshot manifest `{digest_missing}` not found",
                        }
                    ),
                )
            return (404, "application/json", json.dumps({"error": "not_found"}))

        with _MockApiServer(handler) as srv:
            with Client(srv.url, keep_alive=False) as client:
                # Uppercase input normalized to lowercase on the wire.
                res_a = client.delete_snapshot(digest_a.upper())
                self.assertEqual(
                    res_a, ApiDeletedSnapshot(deleted=True, manifest_digest=digest_a)
                )
                self.assertEqual(
                    res_a.to_dict(), {"deleted": True, "manifest_digest": digest_a}
                )

                # Optional tenant_id query parameter.
                res_b = client.delete_snapshot(digest_b, tenant_id=42)
                self.assertEqual(
                    res_b, ApiDeletedSnapshot(deleted=True, manifest_digest=digest_b)
                )

                # Plain-text fallback `deleted <hex64>\n`.
                res_c = client.delete_snapshot(digest_c)
                self.assertEqual(
                    res_c, ApiDeletedSnapshot(deleted=True, manifest_digest=digest_c)
                )

                # 404 snapshot_not_found raises NotFoundError with error code.
                with self.assertRaises(NotFoundError) as ctx:
                    client.delete_snapshot(digest_missing)
                self.assertEqual(ctx.exception.status, 404)
                self.assertEqual(ctx.exception.code, "snapshot_not_found")

            self.assertEqual(len(srv.recorded), 4)
            self.assertEqual(srv.recorded[0]["method"], "DELETE")
            self.assertEqual(srv.recorded[0]["path"], f"/v1/snapshots/{digest_a}")
            self.assertEqual(
                srv.recorded[1]["path"], f"/v1/snapshots/{digest_b}?tenant_id=42"
            )
            self.assertEqual(srv.recorded[2]["path"], f"/v1/snapshots/{digest_c}")
            self.assertEqual(srv.recorded[3]["path"], f"/v1/snapshots/{digest_missing}")

    def test_delete_snapshot_rejects_invalid_inputs_without_hitting_network(self) -> None:
        def handler(_rec: dict[str, Any]) -> tuple[int, str, str]:
            return (500, "application/json", json.dumps({"error": "should_not_be_called"}))

        invalid_digests: list[Any] = [
            "",
            "not-a-digest",
            "00" * 32,
            "aa" * 31,
            "aa" * 33,
            "../etc/passwd",
            "../../v1/sandboxes",
            "aa/bb",
            "aa\\bb",
            f" {'aa' * 32} ",
            f"{'aa' * 32}?tenant_id=1",
            12345,
        ]

        with _MockApiServer(handler) as srv:
            with Client(srv.url, keep_alive=False) as client:
                for bad in invalid_digests:
                    with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                        client.delete_snapshot(bad)
                for bad_tid in (-1, True, 1 << 64):
                    with self.assertRaises(ValueError):
                        client.delete_snapshot("aa" * 32, tenant_id=bad_tid)  # type: ignore[arg-type]
            self.assertEqual(srv.recorded, [])

    def test_resume_without_manifest_digest_defaults_to_last_snapshot(self) -> None:
        explicit_hex = "ee" * 32

        def handler(rec: dict[str, Any]) -> tuple[int, str, str]:
            if rec["method"] == "POST" and rec["path"] == "/v1/sandboxes":
                return (
                    201,
                    "application/json",
                    json.dumps({"job_id": "job-0000000000000007", "state": "running"}),
                )
            return (404, "application/json", json.dumps({"error": "not_found"}))

        with _MockApiServer(handler) as srv:
            with Client(srv.url, keep_alive=False) as client:
                # 1. Client.resume_sandbox without manifest_digest.
                info1 = client.resume_sandbox("job-0000000000000007")
                self.assertEqual(info1.job_id, "job-0000000000000007")
                self.assertEqual(info1.state, "running")

                # 2. Client.create_sandbox(mode="resume", job_id="job-0000000000000007") without manifest_digest.
                info2 = client.create_sandbox(mode=CreateMode.RESUME, job_id="job-0000000000000007")
                self.assertEqual(info2.job_id, "job-0000000000000007")

                # 3. High-level Sandbox.resume("job-0000000000000007") without manifest_digest.
                sb = Sandbox.resume("job-0000000000000007", client=client)
                self.assertEqual(sb.id, "job-0000000000000007")

                # 4. Explicit manifest_digest is still forwarded when provided.
                info4 = client.resume_sandbox("job-0000000000000007", manifest_digest=explicit_hex)
                self.assertEqual(info4.job_id, "job-0000000000000007")

            self.assertEqual(len(srv.recorded), 4)
            for idx in (0, 1, 2):
                payload = json.loads(srv.recorded[idx]["body"])
                self.assertEqual(payload["mode"], "resume")
                self.assertEqual(payload["job_id"], "job-0000000000000007")
                self.assertNotIn("manifest_digest", payload)

            payload4 = json.loads(srv.recorded[3]["body"])
            self.assertEqual(payload4["mode"], "resume")
            self.assertEqual(payload4["job_id"], "job-0000000000000007")
            self.assertEqual(payload4["manifest_digest"], explicit_hex)


if __name__ == "__main__":
    unittest.main()
