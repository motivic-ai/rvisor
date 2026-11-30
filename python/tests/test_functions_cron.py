"""Unit, validation, mock-server, and optional live API tests for `/v1/functions*` and `/v1/triggers/cron*`."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest
from typing import Any
from urllib.parse import parse_qs, urlparse

from rvisor import (
    ApiError,
    Client,
    CronTrigger,
    CronTriggerList,
    DeleteCronTriggerResponse,
    DeleteFunctionPoolResponse,
    FunctionPool,
    FunctionPoolList,
    JobRuntime,
    JobTier,
    NotFoundError,
)


class _MockFunctionsCronServer:
    """In-process HTTP/1.1 mock implementing `/v1/functions*`, `/v1/internal/functions`,
    `/v1/triggers/cron*`, and `/v1/internal/triggers/cron`."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.functions: dict[tuple[int, str], dict[str, Any]] = {}
        self.triggers: dict[tuple[int, str], dict[str, Any]] = {}
        self.next_schedule_id = 1
        self.requests: list[tuple[str, str, Any]] = []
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

            def _query_tid(self, parsed: Any) -> int | None:
                qs = parse_qs(parsed.query)
                if "tenant_id" in qs and qs["tenant_id"]:
                    return int(qs["tenant_id"][0])
                return None

            def do_POST(self) -> None:
                parsed = urlparse(self.path)
                path = parsed.path
                body = self._read_json()
                with parent._lock:
                    parent.requests.append(("POST", self.path, body))
                    if path == "/v1/functions":
                        tid = int(body.get("tenant_id") or 1)
                        name = body["name"]
                        if (tid, name) in parent.functions:
                            self._send_json(409, {"error": "already_exists", "message": "duplicate"})
                            return
                        rec: dict[str, Any] = {
                            "name": name,
                            "tenant_id": tid,
                            "queue_object_id": int(body["queue_object_id"]),
                            "shape_class": int(body.get("shape_class", 0)),
                            "cpu_millis": int(body.get("cpu_millis", 1000)),
                            "memory_mib": int(body.get("memory_mib", 512)),
                            "tier": body.get("tier", "spot"),
                            "runtime": body.get("runtime", "rvisor"),
                            "target_concurrency": int(body.get("target_concurrency", 1)),
                            "min_replicas": int(body.get("min_replicas", 0)),
                            "max_replicas": int(body.get("max_replicas", 16)),
                            "buffer_replicas": int(body.get("buffer_replicas", 0)),
                            "scaleup_window_ms": int(body.get("scaleup_window_ms", 0)),
                            "scaledown_window_ms": int(body.get("scaledown_window_ms", 60000)),
                            "stale_after_ms": int(body.get("stale_after_ms", 10000)),
                            "created_at_unix_ms": 1700000000000,
                            "updated_at_unix_ms": 1700000000000,
                        }
                        if body.get("image") is not None:
                            rec["image"] = body["image"]
                        if body.get("spec_digest") is not None:
                            rec["spec_digest"] = body["spec_digest"]
                        if body.get("queue_age_target_ms") is not None:
                            rec["queue_age_target_ms"] = int(body["queue_age_target_ms"])
                        parent.functions[(tid, name)] = rec
                        self._send_json(201, rec)
                        return

                    if path == "/v1/triggers/cron":
                        tid = int(body.get("tenant_id") or 1)
                        name = body["name"]
                        if (tid, name) in parent.triggers:
                            self._send_json(409, {"error": "already_exists", "message": "duplicate"})
                            return
                        sid = parent.next_schedule_id
                        parent.next_schedule_id += 1
                        enabled = bool(body.get("enabled", True))
                        rec = {
                            "schedule_id": sid,
                            "tenant_id": tid,
                            "name": name,
                            "expr": body["expr"],
                            "target_function": body.get("target_function"),
                            "target_image": body.get("target_image"),
                            "spec_digest": body.get("spec_digest"),
                            "at_least_once": bool(body.get("at_least_once", True)),
                            "cancel_existing_run": bool(body.get("cancel_existing_run", False)),
                            "enabled": enabled,
                            "next_firing_unix_sec": 1700006400 if enabled else None,
                            "last_fired_unix_sec": None,
                            "created_at_unix_ms": 1700000000000,
                            "updated_at_unix_ms": 1700000000000,
                        }
                        parent.triggers[(tid, name)] = rec
                        self._send_json(201, rec)
                        return
                self._send_json(404, {"error": "not_found", "message": "unknown route"})

            def do_GET(self) -> None:
                parsed = urlparse(self.path)
                path = parsed.path
                qtid = self._query_tid(parsed)
                with parent._lock:
                    parent.requests.append(("GET", self.path, None))
                    if path == "/v1/functions":
                        items = [
                            v for (t, _), v in sorted(parent.functions.items())
                            if qtid is None or t == qtid
                        ]
                        self._send_json(200, {"functions": items})
                        return
                    if path == "/v1/internal/functions":
                        items = [v for _, v in sorted(parent.functions.items())]
                        self._send_json(200, {"functions": items})
                        return
                    if path.startswith("/v1/functions/"):
                        name = path.removeprefix("/v1/functions/")
                        tid = qtid or 1
                        rec = parent.functions.get((tid, name))
                        if rec is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        self._send_json(200, rec)
                        return
                    if path in ("/v1/triggers/cron", "/v1/internal/triggers/cron"):
                        items = [
                            v for (t, _), v in sorted(parent.triggers.items())
                            if qtid is None or t == qtid
                        ]
                        self._send_json(200, {"triggers": items})
                        return
                    if path.startswith("/v1/triggers/cron/"):
                        name = path.removeprefix("/v1/triggers/cron/")
                        tid = qtid or 1
                        rec = parent.triggers.get((tid, name))
                        if rec is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        self._send_json(200, rec)
                        return
                self._send_json(404, {"error": "not_found", "message": "unknown route"})

            def do_PATCH(self) -> None:
                parsed = urlparse(self.path)
                path = parsed.path
                qtid = self._query_tid(parsed)
                body = self._read_json()
                with parent._lock:
                    parent.requests.append(("PATCH", self.path, body))
                    if path.startswith("/v1/functions/"):
                        name = path.removeprefix("/v1/functions/")
                        tid = qtid or 1
                        rec = parent.functions.get((tid, name))
                        if rec is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        for key in ("image", "spec_digest", "queue_age_target_ms"):
                            if key in body:
                                if body[key] is None:
                                    rec.pop(key, None)
                                else:
                                    rec[key] = body[key]
                        for key in (
                            "queue_object_id",
                            "shape_class",
                            "cpu_millis",
                            "memory_mib",
                            "tier",
                            "target_concurrency",
                            "min_replicas",
                            "max_replicas",
                            "buffer_replicas",
                            "scaleup_window_ms",
                            "scaledown_window_ms",
                            "stale_after_ms",
                        ):
                            if key in body:
                                rec[key] = body[key]
                        rec["updated_at_unix_ms"] += 1
                        self._send_json(200, rec)
                        return
                    if path.startswith("/v1/triggers/cron/"):
                        name = path.removeprefix("/v1/triggers/cron/")
                        tid = qtid or 1
                        rec = parent.triggers.get((tid, name))
                        if rec is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        for key in (
                            "expr",
                            "target_function",
                            "target_image",
                            "spec_digest",
                            "at_least_once",
                            "cancel_existing_run",
                            "enabled",
                        ):
                            if key in body:
                                rec[key] = body[key]
                        rec["next_firing_unix_sec"] = 1700009000 if rec["enabled"] else None
                        rec["updated_at_unix_ms"] += 1
                        self._send_json(200, rec)
                        return
                self._send_json(404, {"error": "not_found", "message": "unknown route"})

            def do_DELETE(self) -> None:
                parsed = urlparse(self.path)
                path = parsed.path
                qtid = self._query_tid(parsed)
                with parent._lock:
                    parent.requests.append(("DELETE", self.path, None))
                    if path.startswith("/v1/functions/"):
                        name = path.removeprefix("/v1/functions/")
                        tid = qtid or 1
                        if parent.functions.pop((tid, name), None) is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        self._send_json(200, {"deleted": True, "name": name})
                        return
                    if path.startswith("/v1/triggers/cron/"):
                        name = path.removeprefix("/v1/triggers/cron/")
                        tid = qtid or 1
                        if parent.triggers.pop((tid, name), None) is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        self._send_json(200, {"deleted": True, "name": name})
                        return
                self._send_json(404, {"error": "not_found", "message": "unknown route"})

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._server.server_address[1]}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    def __enter__(self) -> _MockFunctionsCronServer:
        self._thread.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5.0)


def _find_api_bin() -> Path | None:
    repo_root = Path(__file__).resolve().parents[2]
    for profile in ("debug", "release"):
        candidate = repo_root / "target" / profile / "rvisor-infra-api"
        if candidate.is_file():
            return candidate
    return None


class FunctionsCronSdkTests(unittest.TestCase):
    def test_validation_rejects_bad_inputs(self) -> None:
        client = Client(url="http://127.0.0.1:1")
        try:
            with self.assertRaises(ValueError):
                client.create_function("infer", 10)  # missing image & spec_digest
            with self.assertRaises(ValueError):
                client.create_function("UPPER", 10, image="img")
            with self.assertRaises(ValueError):
                client.create_function("infer", 0, image="img")
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", min_replicas=5, max_replicas=2)
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", scaleup_window_ms=3_600_001)
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", runtime="vm")
            with self.assertRaises(ValueError):
                client.get_function("../evil")
            with self.assertRaises(ValueError):
                client.create_cron_trigger("nightly", "0 2 * * *")  # missing target
            with self.assertRaises(ValueError):
                client.create_cron_trigger("nightly", "* * * *", target_function="fn")
            with self.assertRaises(ValueError):
                client.create_cron_trigger("-bad", "0 2 * * *", target_function="fn")
            with self.assertRaises(ValueError):
                client.delete_cron_trigger("a/b")
        finally:
            client.close()

    def test_mock_functions_and_cron_full_crud(self) -> None:
        with _MockFunctionsCronServer() as srv:
            client = Client(url=srv.url, api_key="test-key")
            try:
                # Functions CRUD
                fn = client.create_function(
                    "infer",
                    77,
                    image="registry.local/infer:v1",
                    tier=JobTier.SPOT,
                    queue_age_target_ms=250,
                )
                self.assertIsInstance(fn, FunctionPool)
                self.assertEqual(fn.name, "infer")
                self.assertEqual(fn.queue_object_id, 77)
                self.assertEqual(fn.tier, JobTier.SPOT)
                self.assertEqual(fn.runtime, JobRuntime.RVISOR)
                self.assertEqual(fn.queue_age_target_ms, 250)
                self.assertEqual(FunctionPool.from_dict(fn.to_dict()), fn)

                got = client.get_function("infer")
                self.assertEqual(got, fn)

                lst = client.list_functions()
                self.assertIsInstance(lst, FunctionPoolList)
                self.assertEqual(len(lst.functions), 1)
                self.assertEqual(client.list_internal_functions(), lst)

                # Explicit None clears queue_age_target_ms via JSON null; omitted fields stay untouched.
                patched = client.update_function(
                    "infer",
                    min_replicas=2,
                    max_replicas=32,
                    queue_age_target_ms=None,
                )
                self.assertEqual(patched.min_replicas, 2)
                self.assertEqual(patched.max_replicas, 32)
                self.assertIsNone(patched.queue_age_target_ms)
                self.assertEqual(patched.image, "registry.local/infer:v1")

                deleted = client.delete_function("infer")
                self.assertIsInstance(deleted, DeleteFunctionPoolResponse)
                self.assertTrue(deleted.deleted)
                self.assertEqual(deleted.name, "infer")

                with self.assertRaises(NotFoundError):
                    client.get_function("infer")

                # Cron CRUD
                trig = client.create_cron_trigger(
                    "nightly-backup",
                    "0 2 * * *",
                    target_function="backup-fn",
                )
                self.assertIsInstance(trig, CronTrigger)
                self.assertEqual(trig.name, "nightly-backup")
                self.assertTrue(trig.at_least_once)
                self.assertFalse(trig.cancel_existing_run)
                self.assertTrue(trig.enabled)
                self.assertEqual(CronTrigger.from_dict(trig.to_dict()), trig)

                trig_list = client.list_cron_triggers()
                self.assertIsInstance(trig_list, CronTriggerList)
                self.assertEqual(len(trig_list.triggers), 1)
                self.assertEqual(client.list_internal_cron_triggers(), trig_list)

                patched_trig = client.update_cron_trigger(
                    "nightly-backup",
                    expr="*/15 * * * *",
                    target_function=None,
                    target_image="ghcr.io/rvisor/backup:v2",
                    at_least_once=False,
                    cancel_existing_run=True,
                    enabled=False,
                )
                self.assertEqual(patched_trig.expr, "*/15 * * * *")
                self.assertIsNone(patched_trig.target_function)
                self.assertEqual(patched_trig.target_image, "ghcr.io/rvisor/backup:v2")
                self.assertFalse(patched_trig.at_least_once)
                self.assertTrue(patched_trig.cancel_existing_run)
                self.assertFalse(patched_trig.enabled)
                self.assertIsNone(patched_trig.next_firing_unix_sec)

                del_trig = client.delete_cron_trigger("nightly-backup")
                self.assertIsInstance(del_trig, DeleteCronTriggerResponse)
                self.assertTrue(del_trig.deleted)
                with self.assertRaises(NotFoundError):
                    client.get_cron_trigger("nightly-backup")
            finally:
                client.close()

    def test_live_api_roundtrip_if_built(self) -> None:
        api_bin = _find_api_bin()
        if api_bin is None:
            self.skipTest("rvisor-infra-api binary not built in target/{debug,release}")

        admin_key = "py-live-fn-cron-admin"
        with tempfile.TemporaryDirectory(prefix="rvisor-py-fn-cron-") as tmpdir:
            proc = subprocess.Popen(
                [
                    str(api_bin),
                    "--listen",
                    "127.0.0.1:0",
                    "--state-dir",
                    os.path.join(tmpdir, "state"),
                    "--api-key",
                    admin_key,
                    "--ready-timeout-ms",
                    "200",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            try:
                assert proc.stdout is not None
                base_url = None
                for line in proc.stdout:
                    line = line.strip()
                    if line.startswith("listening="):
                        base_url = "http://" + line.removeprefix("listening=")
                        break
                self.assertIsNotNone(base_url, "rvisor-infra-api did not report listening=")
                assert base_url is not None

                client = Client(url=base_url, api_key=admin_key)
                try:
                    fn = client.create_function(
                        "py-infer",
                        501,
                        image="registry.local/py:v1",
                        queue_age_target_ms=300,
                    )
                    self.assertEqual(fn.name, "py-infer")
                    self.assertEqual(fn.queue_age_target_ms, 300)
                    cleared = client.update_function("py-infer", queue_age_target_ms=None)
                    self.assertIsNone(cleared.queue_age_target_ms)
                    internal = client.list_internal_functions()
                    self.assertEqual([f.name for f in internal.functions], ["py-infer"])
                    self.assertTrue(client.delete_function("py-infer").deleted)

                    trig = client.create_cron_trigger(
                        "py-nightly",
                        "0 3 * * *",
                        target_function="py-infer",
                    )
                    self.assertEqual(trig.name, "py-nightly")
                    self.assertIsNotNone(trig.next_firing_unix_sec)
                    with self.assertRaises(ApiError) as ctx:
                        client.create_cron_trigger("py-nightly", "0 3 * * *", target_function="py-infer")
                    self.assertEqual(ctx.exception.status, 409)
                    disabled = client.update_cron_trigger("py-nightly", enabled=False)
                    self.assertIsNone(disabled.next_firing_unix_sec)
                    self.assertTrue(client.delete_cron_trigger("py-nightly").deleted)
                finally:
                    client.close()
            finally:
                proc.kill()
                proc.wait(timeout=5)
                if proc.stdout is not None:
                    proc.stdout.close()


if __name__ == "__main__":
    unittest.main()
