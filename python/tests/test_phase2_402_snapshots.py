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
from rvisor import Client, NotFoundError, Sandbox
from rvisor.ids import ID_PREFIX_SNAP, format_opaque_id_u64
from rvisor.types import DeletedResponse, SandboxInfo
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
        self.assertIsNot(DeletedResponse, RegistryDeleteSnapshotResponse)

    def test_last_snapshot_parsing_get_list_and_kv(self) -> None:
        snap_a = format_opaque_id_u64(ID_PREFIX_SNAP, 1)
        snap_b = format_opaque_id_u64(ID_PREFIX_SNAP, 2)

        def handler(rec: dict[str, Any]) -> tuple[int, str, str]:
            if rec["method"] == "GET" and rec["path"] == "/v1/sandboxes/job-0000000000000001":
                return (
                    200,
                    "application/json",
                    json.dumps(
                        {
                            "job_id": "job-0000000000000001",
                            "state": "stopped",
                            "last_snapshot_id": snap_a,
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
                    f"job_id=job-0000000000000003\nstate=stopped\nlast_snapshot_id={snap_b}\n",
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
                                    "last_snapshot_id": snap_a,
                                },
                                {
                                    "job_id": "job-0000000000000002",
                                    "state": "running",
                                    "last_snapshot_id": None,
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
                self.assertEqual(stopped.last_snapshot, snap_a)
                stopped_dict = stopped.to_dict()
                self.assertEqual(stopped_dict["last_snapshot_id"], snap_a)
                self.assertEqual(SandboxInfo.from_dict(stopped_dict), stopped)

                running = client.get_sandbox("job-0000000000000002")
                self.assertIsNone(running.last_snapshot)
                self.assertNotIn("last_snapshot_id", running.to_dict())
                self.assertEqual(SandboxInfo.from_dict(running.to_dict()), running)

                kv_stopped = client.get_sandbox("job-0000000000000003")
                self.assertEqual(kv_stopped.last_snapshot, snap_b)

                listed = client.list_sandboxes()
                self.assertEqual(len(listed), 2)
                self.assertEqual(listed[0].last_snapshot, snap_a)
                self.assertIsNone(listed[1].last_snapshot)

                sb = Sandbox.from_id("job-0000000000000001", client=client)
                self.assertEqual(sb.last_snapshot, snap_a)

        with self.assertRaises(ValueError):
            SandboxInfo.from_dict(
                {"job_id": "job-0000000000000009", "state": "stopped", "last_snapshot_id": "not-snap"}
            )
        with self.assertRaises(ValueError):
            SandboxInfo.from_dict({"job_id": "job-0000000000000009", "state": "stopped", "last_snapshot_id": 123})

    def test_delete_snapshot_success_tenant_id_and_404(self) -> None:
        snap_a = format_opaque_id_u64(ID_PREFIX_SNAP, 10)
        snap_b = format_opaque_id_u64(ID_PREFIX_SNAP, 20)
        snap_missing = format_opaque_id_u64(ID_PREFIX_SNAP, 99)

        def handler(rec: dict[str, Any]) -> tuple[int, str, str]:
            if rec["method"] != "DELETE":
                return (405, "application/json", json.dumps({"error": "method_not_allowed"}))
            if rec["path"] == f"/v1/snapshots/{snap_a}":
                return (
                    200,
                    "application/json",
                    json.dumps({"deleted": True, "id": snap_a}),
                )
            if rec["path"] == f"/v1/snapshots/{snap_b}?tenant_id=42":
                return (
                    200,
                    "application/json",
                    json.dumps({"deleted": True, "id": snap_b}),
                )
            if rec["path"] == f"/v1/snapshots/{snap_missing}":
                return (
                    404,
                    "application/json",
                    json.dumps(
                        {
                            "error": "snapshot_not_found",
                            "message": f"snapshot {snap_missing} not found",
                        }
                    ),
                )
            return (404, "application/json", json.dumps({"error": "not_found"}))

        with _MockApiServer(handler) as srv:
            with Client(srv.url, keep_alive=False) as client:
                res_a = client.delete_snapshot(snap_a)
                self.assertEqual(res_a, DeletedResponse(deleted=True, id=snap_a))
                self.assertEqual(res_a.to_dict(), {"deleted": True, "id": snap_a})

                res_b = client.delete_snapshot(snap_b, tenant_id=42)
                self.assertEqual(res_b, DeletedResponse(deleted=True, id=snap_b))

                with self.assertRaises(NotFoundError) as ctx:
                    client.delete_snapshot(snap_missing)
                self.assertEqual(ctx.exception.status, 404)
                self.assertEqual(ctx.exception.code, "snapshot_not_found")

            self.assertEqual(len(srv.recorded), 3)
            self.assertEqual(srv.recorded[0]["method"], "DELETE")
            self.assertEqual(srv.recorded[0]["path"], f"/v1/snapshots/{snap_a}")
            self.assertEqual(srv.recorded[1]["path"], f"/v1/snapshots/{snap_b}?tenant_id=42")
            self.assertEqual(srv.recorded[2]["path"], f"/v1/snapshots/{snap_missing}")

    def test_delete_snapshot_rejects_invalid_inputs_without_hitting_network(self) -> None:
        def handler(_rec: dict[str, Any]) -> tuple[int, str, str]:
            return (500, "application/json", json.dumps({"error": "should_not_be_called"}))

        valid_snap = format_opaque_id_u64(ID_PREFIX_SNAP, 1)
        invalid_ids: list[Any] = [
            "",
            "not-a-snap-id",
            "aa" * 32,
            "../etc/passwd",
            "../../v1/sandboxes",
            "snap-short",
            f" {valid_snap} ",
            f"{valid_snap}?tenant_id=1",
            12345,
        ]

        with _MockApiServer(handler) as srv:
            with Client(srv.url, keep_alive=False) as client:
                for bad in invalid_ids:
                    with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                        client.delete_snapshot(bad)
                for bad_tid in (-1, True, 1 << 64):
                    with self.assertRaises(ValueError):
                        client.delete_snapshot(valid_snap, tenant_id=bad_tid)  # type: ignore[arg-type]
            self.assertEqual(srv.recorded, [])

    def test_resume_without_snapshot_id_defaults_to_last_snapshot(self) -> None:
        explicit_snap = format_opaque_id_u64(ID_PREFIX_SNAP, 77)

        def handler(rec: dict[str, Any]) -> tuple[int, str, str]:
            if rec["method"] == "POST" and rec["path"] == "/v1/sandboxes/job-0000000000000007/resume":
                return (
                    200,
                    "application/json",
                    json.dumps({"job_id": "job-0000000000000007", "state": "running"}),
                )
            return (404, "application/json", json.dumps({"error": "not_found"}))

        with _MockApiServer(handler) as srv:
            with Client(srv.url, keep_alive=False) as client:
                # 1. Client.resume_sandbox without snapshot_id.
                info1 = client.resume_sandbox("job-0000000000000007")
                self.assertEqual(info1.job_id, "job-0000000000000007")
                self.assertEqual(info1.state, "running")

                # 2. High-level Sandbox.resume("job-0000000000000007") without snapshot.
                sb = Sandbox.resume("job-0000000000000007", client=client)
                self.assertEqual(sb.id, "job-0000000000000007")

                # 3. Explicit snapshot_id is forwarded when provided.
                info3 = client.resume_sandbox("job-0000000000000007", snapshot_id=explicit_snap)
                self.assertEqual(info3.job_id, "job-0000000000000007")

            self.assertEqual(len(srv.recorded), 3)
            for idx in (0, 1):
                payload = json.loads(srv.recorded[idx]["body"])
                self.assertNotIn("snapshot_id", payload)
                self.assertTrue(srv.recorded[idx]["headers"].get("idempotency-key"))

            payload3 = json.loads(srv.recorded[2]["body"])
            self.assertEqual(payload3["snapshot_id"], explicit_snap)


if __name__ == "__main__":
    unittest.main()
