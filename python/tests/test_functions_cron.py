"""Unit, validation, mock-server, and optional live API tests for `/v1/functions*` and `/v1/triggers/cron*`."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import unittest
from typing import Any
from urllib.parse import parse_qs, urlparse

from rvisor import (
    ApiError,
    NotFoundError,
    TransportError,
)
from rvisor.admin import AdminClient as Client, ScaleFunctionResponse
from rvisor.errors import RevisionConflictError
from rvisor.types import (
    CronTrigger,
    CronTriggerList,
    DeleteCronTriggerResponse,
    DeleteFunctionPoolResponse,
    FunctionPool,
    FunctionPoolList,
    FunctionQueueSample,
    FunctionRevision,
    FunctionRevisionStatus,
    FunctionStatus,
    JobRuntime,
    JobTier,
    RetireFunctionRevisionResponse,
)


class _MockFunctionsCronServer:
    """In-process HTTP/1.1 mock implementing `/v1/functions*`, `/v1/internal/functions*`,
    `/v1/triggers/cron*`, and `/v1/internal/triggers/cron`."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        # (tid, name) -> {"record": dict, "highest_revision": int, "revisions": dict[int, dict]}
        self.functions: dict[tuple[int, str], dict[str, Any]] = {}
        self.triggers: dict[tuple[int, str], dict[str, Any]] = {}
        self.tenant_keys: dict[str, int] = {}
        self.fail_delete_names: set[str] = set()
        self.next_schedule_id = 1
        self.requests: list[tuple[str, str, Any]] = []
        self.auth_log: list[tuple[str, str, str | None]] = []
        parent = self

        def public_entry(entry: dict[str, Any]) -> dict[str, Any]:
            rec = dict(entry["record"])
            cur_rev = rec["revision"]
            rec["next_revision"] = entry["highest_revision"] + 1
            revs = []
            for rnum in sorted(entry["revisions"]):
                rm = entry["revisions"][rnum]
                item: dict[str, Any] = {
                    "revision": rnum,
                    "queue_object_id": rm["queue_object_id"],
                    "created_at_unix_ms": rm["created_at_unix_ms"],
                    "current": rnum == cur_rev,
                }
                if rm.get("image") is not None:
                    item["image"] = rm["image"]
                if rm.get("spec_digest") is not None:
                    item["spec_digest"] = rm["spec_digest"]
                revs.append(item)
            rec["revisions"] = revs
            return rec

        def internal_rows(entry: dict[str, Any]) -> list[dict[str, Any]]:
            rows = []
            cur_rev = entry["record"]["revision"]
            ordered_revs = [cur_rev] + [
                rnum for rnum in sorted(entry["revisions"]) if rnum != cur_rev
            ]
            for rnum in ordered_revs:
                rm = entry["revisions"][rnum]
                row = dict(entry["record"])
                row["revision"] = rnum
                row["queue_object_id"] = rm["queue_object_id"]
                if rm.get("image") is not None:
                    row["image"] = rm["image"]
                else:
                    row.pop("image", None)
                if rm.get("spec_digest") is not None:
                    row["spec_digest"] = rm["spec_digest"]
                else:
                    row.pop("spec_digest", None)
                if rnum != cur_rev:
                    row["min_replicas"] = 0
                    row["buffer_replicas"] = 0
                row["current"] = rnum == cur_rev
                rows.append(row)
            return rows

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

            def _bearer_token(self) -> str | None:
                auth = self.headers.get("Authorization")
                if auth and auth.startswith("Bearer "):
                    return auth.removeprefix("Bearer ").strip()
                return None

            def _caller_tenant(self) -> int | None:
                tok = self._bearer_token()
                if tok is not None and tok in parent.tenant_keys:
                    return parent.tenant_keys[tok]
                return None

            def do_POST(self) -> None:
                parsed = urlparse(self.path)
                path = parsed.path
                qtid = self._query_tid(parsed)
                body = self._read_json()
                with parent._lock:
                    tok = self._bearer_token()
                    caller_tid = self._caller_tenant()
                    parent.requests.append(("POST", self.path, body))
                    parent.auth_log.append(("POST", path, tok))
                    if path == "/v1/tenants":
                        if caller_tid is not None:
                            self._send_json(403, {"error": "forbidden", "message": "admin only"})
                            return
                        tid = int(body["tenant_id"])
                        resp: dict[str, Any] = {
                            "tenant_id": tid,
                            "name": body.get("name") or f"tenant-{tid}",
                            "quota_mode": body.get("quota_mode") or "home_shard",
                            "enabled": True,
                            "created_at_unix_ms": 1700000000000,
                        }
                        if body.get("issue_key"):
                            key = body.get("initial_api_key") or f"rvk_mock_tenant_{tid}"
                            parent.tenant_keys[key] = tid
                            resp["key_id"] = f"key-{tid}"
                            resp["api_key"] = key
                        self._send_json(201, resp)
                        return
                    if path == "/v1/functions":
                        if caller_tid is not None:
                            tid = caller_tid
                        else:
                            tid = int(body.get("tenant_id") if body.get("tenant_id") is not None else 1)
                        name = body["name"]
                        if (tid, name) in parent.functions:
                            self._send_json(409, {"error": "already_exists", "message": "duplicate"})
                            return
                        tc = int(body.get("target_concurrency", 1))
                        mc = int(body["max_concurrency"]) if "max_concurrency" in body else tc
                        if mc < tc:
                            self._send_json(
                                400,
                                {
                                    "error": "invalid_request",
                                    "message": "`max_concurrency` must be >= `target_concurrency`",
                                },
                            )
                            return
                        rec: dict[str, Any] = {
                            "name": name,
                            "tenant_id": tid,
                            "revision": 1,
                            "queue_object_id": int(body["queue_object_id"]),
                            "shape_class": int(body.get("shape_class", 0)),
                            "cpu_millis": int(body.get("cpu_millis", 1000)),
                            "memory_mib": int(body.get("memory_mib", 512)),
                            "tier": body.get("tier", "spot"),
                            "runtime": body.get("runtime", "rvisor"),
                            "target_concurrency": tc,
                            "max_concurrency": mc,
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
                        rev1 = {
                            "revision": 1,
                            "queue_object_id": rec["queue_object_id"],
                            "image": rec.get("image"),
                            "spec_digest": rec.get("spec_digest"),
                            "created_at_unix_ms": 1700000000000,
                            "desired": 0,
                            "starting": 0,
                            "ready": 0,
                            "stopping": 0,
                            "sample": None,
                        }
                        entry = {
                            "record": rec,
                            "highest_revision": 1,
                            "revisions": {1: rev1},
                        }
                        parent.functions[(tid, name)] = entry
                        self._send_json(201, public_entry(entry))
                        return

                    if path == "/v1/internal/functions/scale":
                        if caller_tid is not None:
                            self._send_json(403, {"error": "forbidden", "message": "admin only"})
                            return
                        tid = int(body["tenant_id"])
                        name = body["name"]
                        rev = int(body["revision"])
                        desired = int(body["desired_replicas"])
                        entry = parent.functions.get((tid, name))
                        if entry is None:
                            self._send_json(404, {"error": "not_found", "message": "function pool not found"})
                            return
                        rm = entry["revisions"].get(rev)
                        if rm is None:
                            self._send_json(404, {"error": "not_found", "message": "function revision not found"})
                            return
                        is_cur = entry["record"]["revision"] == rev
                        min_b = entry["record"]["min_replicas"] if is_cur else 0
                        clamped = max(min_b, min(desired, entry["record"]["max_replicas"]))
                        rm["desired"] = clamped
                        rm["starting"] = 0
                        rm["ready"] = clamped
                        rm["stopping"] = 0
                        rm["sample"] = dict(body["sample"])
                        self._send_json(
                            200,
                            {
                                "revision": rev,
                                "desired": clamped,
                                "starting": 0,
                                "ready": clamped,
                                "stopping": 0,
                            },
                        )
                        return

                    if path.startswith("/v1/functions/") and path.endswith("/rollback"):
                        name = path.removeprefix("/v1/functions/").removesuffix("/rollback")
                        tid = caller_tid if caller_tid is not None else (qtid if qtid is not None else 1)
                        entry = parent.functions.get((tid, name))
                        if entry is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        rev = int(body["revision"])
                        rm = entry["revisions"].get(rev)
                        if rm is None:
                            self._send_json(404, {"error": "not_found", "message": "revision not found"})
                            return
                        rec = entry["record"]
                        rec["revision"] = rev
                        rec["queue_object_id"] = rm["queue_object_id"]
                        if rm.get("image") is not None:
                            rec["image"] = rm["image"]
                        else:
                            rec.pop("image", None)
                        if rm.get("spec_digest") is not None:
                            rec["spec_digest"] = rm["spec_digest"]
                        else:
                            rec.pop("spec_digest", None)
                        rec["updated_at_unix_ms"] += 1
                        self._send_json(200, public_entry(entry))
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
                    tok = self._bearer_token()
                    caller_tid = self._caller_tenant()
                    parent.requests.append(("GET", self.path, None))
                    parent.auth_log.append(("GET", path, tok))
                    if path == "/v1/functions":
                        filter_tid = caller_tid if caller_tid is not None else qtid
                        items = [
                            public_entry(v)
                            for (t, _), v in sorted(parent.functions.items())
                            if filter_tid is None or t == filter_tid
                        ]
                        self._send_json(200, {"functions": items})
                        return
                    if path == "/v1/internal/functions":
                        if caller_tid is not None:
                            self._send_json(403, {"error": "forbidden", "message": "admin only"})
                            return
                        items: list[dict[str, Any]] = []
                        for _, v in sorted(parent.functions.items()):
                            items.extend(internal_rows(v))
                        self._send_json(200, {"functions": items})
                        return
                    if path.startswith("/v1/functions/") and path.endswith("/status"):
                        name = path.removeprefix("/v1/functions/").removesuffix("/status")
                        tid = caller_tid if caller_tid is not None else (qtid if qtid is not None else 1)
                        entry = parent.functions.get((tid, name))
                        if entry is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        cur_rev = entry["record"]["revision"]
                        revs = []
                        for rnum in sorted(entry["revisions"]):
                            rm = entry["revisions"][rnum]
                            sample = rm["sample"]
                            revs.append(
                                {
                                    "revision": rnum,
                                    "current": rnum == cur_rev,
                                    "desired": rm["desired"],
                                    "starting": rm["starting"],
                                    "ready": rm["ready"],
                                    "stopping": rm["stopping"],
                                    "queued": sample["queued"] if sample is not None else None,
                                    "in_flight": sample["in_flight"] if sample is not None else None,
                                    "oldest_queued_age_ms": (
                                        sample["oldest_queued_age_ms"] if sample is not None else None
                                    ),
                                    "sampled_at_unix_ms": (
                                        sample["sampled_at_unix_ms"] if sample is not None else None
                                    ),
                                }
                            )
                        self._send_json(200, {"name": name, "revisions": revs})
                        return
                    if path.startswith("/v1/functions/"):
                        name = path.removeprefix("/v1/functions/")
                        tid = caller_tid if caller_tid is not None else (qtid if qtid is not None else 1)
                        entry = parent.functions.get((tid, name))
                        if entry is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        self._send_json(200, public_entry(entry))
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
                    tok = self._bearer_token()
                    caller_tid = self._caller_tenant()
                    parent.requests.append(("PATCH", self.path, body))
                    parent.auth_log.append(("PATCH", path, tok))
                    if path.startswith("/v1/functions/"):
                        name = path.removeprefix("/v1/functions/")
                        tid = caller_tid if caller_tid is not None else (qtid if qtid is not None else 1)
                        entry = parent.functions.get((tid, name))
                        if entry is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        existing = entry["record"]
                        cand = dict(existing)
                        for key in ("image", "spec_digest", "queue_age_target_ms"):
                            if key in body:
                                if body[key] is None:
                                    cand.pop(key, None)
                                else:
                                    cand[key] = body[key]
                        if "target_concurrency" in body:
                            cand["target_concurrency"] = body["target_concurrency"]
                            if "max_concurrency" not in body:
                                cand["max_concurrency"] = max(
                                    cand["max_concurrency"], cand["target_concurrency"]
                                )
                        if "max_concurrency" in body:
                            cand["max_concurrency"] = body["max_concurrency"]
                        for key in (
                            "queue_object_id",
                            "shape_class",
                            "cpu_millis",
                            "memory_mib",
                            "tier",
                            "min_replicas",
                            "max_replicas",
                            "buffer_replicas",
                            "scaleup_window_ms",
                            "scaledown_window_ms",
                            "stale_after_ms",
                        ):
                            if key in body:
                                cand[key] = body[key]
                        if cand["max_concurrency"] < cand["target_concurrency"]:
                            self._send_json(
                                400,
                                {
                                    "error": "invalid_request",
                                    "message": "`max_concurrency` must be >= `target_concurrency`",
                                },
                            )
                            return
                        creates_rev = (
                            cand.get("image") != existing.get("image")
                            or cand.get("spec_digest") != existing.get("spec_digest")
                            or cand["queue_object_id"] != existing["queue_object_id"]
                        )
                        if "expected_revision" in body:
                            exp = int(body["expected_revision"])
                            if not creates_rev:
                                self._send_json(
                                    409,
                                    {
                                        "error": "revision_conflict",
                                        "message": (
                                            f"expected new revision {exp}, "
                                            "but patch does not create a new revision"
                                        ),
                                    },
                                )
                                return
                            next_rev = entry["highest_revision"] + 1
                            if exp != next_rev:
                                self._send_json(
                                    409,
                                    {
                                        "error": "revision_conflict",
                                        "message": (
                                            f"expected new revision {exp}, "
                                            f"but next revision is {next_rev}"
                                        ),
                                    },
                                )
                                return
                        if creates_rev:
                            used_qids = {
                                rm["queue_object_id"] for rm in entry["revisions"].values()
                            }
                            if cand["queue_object_id"] in used_qids:
                                self._send_json(
                                    400,
                                    {
                                        "error": "invalid_request",
                                        "message": "new revision requires a fresh queue_object_id",
                                    },
                                )
                                return
                            new_rev = entry["highest_revision"] + 1
                            entry["highest_revision"] = new_rev
                            cand["revision"] = new_rev
                            entry["revisions"][new_rev] = {
                                "revision": new_rev,
                                "queue_object_id": cand["queue_object_id"],
                                "image": cand.get("image"),
                                "spec_digest": cand.get("spec_digest"),
                                "created_at_unix_ms": cand["updated_at_unix_ms"] + 1,
                                "desired": 0,
                                "starting": 0,
                                "ready": 0,
                                "stopping": 0,
                                "sample": None,
                            }
                        cand["updated_at_unix_ms"] += 1
                        entry["record"] = cand
                        self._send_json(200, public_entry(entry))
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
                    tok = self._bearer_token()
                    caller_tid = self._caller_tenant()
                    parent.requests.append(("DELETE", self.path, None))
                    parent.auth_log.append(("DELETE", path, tok))
                    if path.startswith("/v1/functions/") and "/revisions/" in path:
                        rest = path.removeprefix("/v1/functions/")
                        name, rev_str = rest.split("/revisions/", 1)
                        tid = caller_tid if caller_tid is not None else (qtid if qtid is not None else 1)
                        entry = parent.functions.get((tid, name))
                        if entry is None:
                            self._send_json(404, {"error": "not_found", "message": "not found"})
                            return
                        rev = int(rev_str)
                        if rev == entry["record"]["revision"]:
                            self._send_json(
                                400,
                                {"error": "invalid_request", "message": "cannot retire current revision"},
                            )
                            return
                        if entry["revisions"].pop(rev, None) is None:
                            self._send_json(404, {"error": "not_found", "message": "revision not found"})
                            return
                        self._send_json(200, {"deleted": True, "name": name, "revision": rev})
                        return
                    if path.startswith("/v1/functions/"):
                        name = path.removeprefix("/v1/functions/")
                        tid = caller_tid if caller_tid is not None else (qtid if qtid is not None else 1)
                        if name in parent.fail_delete_names:
                            self._send_json(
                                409,
                                {
                                    "error": "job_not_placed",
                                    "message": "starting replica cannot be stopped yet",
                                },
                            )
                            return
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
                client.create_function("infer", 10, image="img", max_concurrency=0)
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", target_concurrency=4, max_concurrency=2)
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", min_replicas=5, max_replicas=2)
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", scaleup_window_ms=3_600_001)
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", runtime="vm")
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", runtime="vivid")
            with self.assertRaises(ValueError):
                client.create_function("infer", 10, image="img", runtime=JobRuntime.VIVID)
            with self.assertRaises(ValueError):
                client.update_function("infer", max_concurrency=0)
            with self.assertRaises(ValueError):
                client.update_function("infer", target_concurrency=4, max_concurrency=2)
            with self.assertRaises(ValueError):
                client.update_function("infer", expected_revision=-1)
            with self.assertRaises(ValueError):
                client.update_function("infer", expected_revision=True)  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                client.get_function("../evil")
            with self.assertRaises(ValueError):
                client.get_function_status("../evil")
            with self.assertRaises(ValueError):
                client.rollback_function("infer", 0)
            with self.assertRaises(ValueError):
                client.retire_function_revision("infer", 0)
            sample = FunctionQueueSample(queued=1, in_flight=0, oldest_queued_age_ms=5, sampled_at_unix_ms=10)
            with self.assertRaises(ValueError):
                client.scale_internal_function(-1, "infer", 1, 1, sample)
            with self.assertRaises(ValueError):
                client.scale_internal_function(1, "BAD", 1, 1, sample)
            with self.assertRaises(ValueError):
                client.scale_internal_function(1, "infer", 0, 1, sample)
            with self.assertRaises(ValueError):
                client.scale_internal_function(1, "infer", 1, -1, sample)
            with self.assertRaises(ValueError):
                client.scale_internal_function(1, "infer", 1, 1, {"queued": 1})  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                client.create_cron_trigger("nightly", "0 2 * * *")  # missing target
            with self.assertRaises(ValueError):
                client.create_cron_trigger("nightly", "* * * *", target_function="fn")
            with self.assertRaises(ValueError):
                client.create_cron_trigger("-bad", "0 2 * * *", target_function="fn")
            with self.assertRaises(ValueError):
                client.delete_cron_trigger("a/b")
            # Non-function routes sharing the query helper must keep rejecting tenant_id=0.
            with self.assertRaises(ValueError):
                client.list_cron_triggers(tenant_id=0)
            with self.assertRaises(ValueError):
                client.list_service_tokens("svc", tenant_id=0)
            with self.assertRaises(ValueError):
                client.list_workspace_service_tokens(tenant_id=0)
        finally:
            client.close()

    def test_type_parsing_strictness_and_unknown_fields(self) -> None:
        # Unknown future fields are tolerated on FunctionPool, FunctionRevision, FunctionStatus, ScaleFunctionResponse.
        pool_dict = {
            "name": "infer",
            "tenant_id": 1,
            "revision": 2,
            "image": "registry.local/infer:v2",
            "queue_object_id": 88,
            "shape_class": 0,
            "cpu_millis": 1000,
            "memory_mib": 512,
            "tier": "spot",
            "runtime": "rvisor",
            "target_concurrency": 2,
            "max_concurrency": 6,
            "min_replicas": 0,
            "max_replicas": 8,
            "buffer_replicas": 0,
            "scaleup_window_ms": 0,
            "scaledown_window_ms": 60000,
            "stale_after_ms": 10000,
            "created_at_unix_ms": 100,
            "updated_at_unix_ms": 200,
            "next_revision": 3,
            "revisions": [
                {
                    "revision": 2,
                    "queue_object_id": 88,
                    "image": "registry.local/infer:v2",
                    "created_at_unix_ms": 200,
                    "current": True,
                    "future_rev_field": "ignored",
                }
            ],
            "future_pool_field": {"nested": True},
        }
        pool = FunctionPool.from_dict(pool_dict)
        self.assertEqual(pool.revision, 2)
        self.assertEqual(pool.max_concurrency, 6)
        self.assertEqual(pool.next_revision, 3)
        self.assertIsNone(pool.current)
        assert pool.revisions is not None
        self.assertEqual(len(pool.revisions), 1)
        self.assertIsInstance(pool.revisions[0], FunctionRevision)
        self.assertEqual(FunctionPool.from_dict(pool.to_dict()), pool)

        # Status with null sample and with full sample, plus unknown fields.
        st = FunctionStatus.from_dict(
            {
                "name": "infer",
                "future": 1,
                "revisions": [
                    {
                        "revision": 1,
                        "current": False,
                        "desired": 0,
                        "starting": 0,
                        "ready": 0,
                        "stopping": 0,
                        "queued": None,
                        "in_flight": None,
                        "oldest_queued_age_ms": None,
                        "sampled_at_unix_ms": None,
                        "extra": "ok",
                    },
                    {
                        "revision": 2,
                        "current": True,
                        "desired": 2,
                        "starting": 0,
                        "ready": 2,
                        "stopping": 0,
                        "queued": 5,
                        "in_flight": 3,
                        "oldest_queued_age_ms": 120,
                        "sampled_at_unix_ms": 1700000001000,
                    },
                ],
            }
        )
        self.assertEqual(st.name, "infer")
        self.assertIsNone(st.revisions[0].sample)
        self.assertEqual(
            st.revisions[1].sample,
            FunctionQueueSample(
                queued=5,
                in_flight=3,
                oldest_queued_age_ms=120,
                sampled_at_unix_ms=1700000001000,
            ),
        )
        self.assertEqual(FunctionStatus.from_dict(st.to_dict()), st)

        # Partial queue sample is rejected strictly.
        with self.assertRaises(ValueError):
            FunctionRevisionStatus.from_dict(
                {
                    "revision": 1,
                    "current": True,
                    "desired": 0,
                    "starting": 0,
                    "ready": 0,
                    "stopping": 0,
                    "queued": 1,
                    "in_flight": None,
                    "oldest_queued_age_ms": None,
                    "sampled_at_unix_ms": None,
                }
            )

        # Invalid revision=0, max_concurrency=0, wrong types, and missing required fields are rejected.
        for bad_updates in (
            {"revision": 0},
            {"max_concurrency": 0},
            {"max_concurrency": True},
            {"tenant_id": -1},
            {"tenant_id": 1.5},
            {"tenant_id": "1"},
            {"tenant_id": True},
            {"tenant_id": (1 << 64)},
            {"cpu_millis": (1 << 32)},
            {"min_replicas": -1},
            {"min_replicas": 1.0},
            {"min_replicas": "0"},
            {"queue_age_target_ms": "bad"},
            {"queue_age_target_ms": -1},
            {"queue_age_target_ms": True},
            {"queue_age_target_ms": 1.5},
            {"created_at_unix_ms": None},
            {"created_at_unix_ms": True},
            {"created_at_unix_ms": "100"},
            {"updated_at_unix_ms": None},
            {"updated_at_unix_ms": -1},
            {"name": 123},
            {"name": ""},
            {"image": 123},
            {"spec_digest": True},
            {"tier": 123},
            {"runtime": "vm"},
            {"runtime": "vivid"},
            {"current": "true"},
            {"next_revision": 0},
        ):
            bad_pool = dict(pool_dict)
            bad_pool.update(bad_updates)
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad_updates}"):
                FunctionPool.from_dict(bad_pool)

        for missing_key in ("created_at_unix_ms", "updated_at_unix_ms"):
            bad_pool = dict(pool_dict)
            bad_pool.pop(missing_key)
            with self.assertRaises(ValueError, msg=f"expected ValueError missing {missing_key}"):
                FunctionPool.from_dict(bad_pool)

        # FunctionRevision strictness (revision=0, required created_at_unix_ms, strict image).
        base_rev = {
            "revision": 1,
            "queue_object_id": 88,
            "image": "registry.local/infer:v1",
            "created_at_unix_ms": 200,
            "current": True,
        }
        for bad_rev_updates in (
            {"revision": 0},
            {"created_at_unix_ms": None},
            {"created_at_unix_ms": True},
            {"image": 42},
            {"spec_digest": False},
            {"current": "true"},
        ):
            bad_rev = dict(base_rev)
            bad_rev.update(bad_rev_updates)
            with self.assertRaises(ValueError, msg=f"expected ValueError for rev {bad_rev_updates}"):
                FunctionRevision.from_dict(bad_rev)
        missing_ts_rev = dict(base_rev)
        missing_ts_rev.pop("created_at_unix_ms")
        with self.assertRaises(ValueError):
            FunctionRevision.from_dict(missing_ts_rev)

        # RetireFunctionRevisionResponse and DeleteFunctionPoolResponse require JSON bool `deleted`.
        for bad_deleted in (None, "true", 1):
            with self.assertRaises(ValueError):
                RetireFunctionRevisionResponse.from_dict(
                    {"deleted": bad_deleted, "name": "infer", "revision": 2}
                )
            with self.assertRaises(ValueError):
                DeleteFunctionPoolResponse.from_dict({"deleted": bad_deleted, "name": "infer"})
        with self.assertRaises(ValueError):
            RetireFunctionRevisionResponse.from_dict({"name": "infer", "revision": 2})
        with self.assertRaises(ValueError):
            DeleteFunctionPoolResponse.from_dict({"name": "infer"})
        with self.assertRaises(ValueError):
            RetireFunctionRevisionResponse.from_dict({"deleted": True, "name": 123, "revision": 2})
        with self.assertRaises(ValueError):
            DeleteFunctionPoolResponse.from_dict({"deleted": True, "name": 123})

    def test_conflict_next_revision_parser_ascii_boundary_and_u64_bounds(self) -> None:
        parse = Client._extract_conflict_next_revision
        u64_max = (1 << 64) - 1
        self.assertEqual(parse(None, "expected new revision 9, but next revision is 2"), 2)
        self.assertEqual(parse(None, "next revision is 42."), 42)
        self.assertEqual(parse(None, f"next revision is {u64_max}"), u64_max)
        # Reject Unicode digits, non-boundary suffixes, zero, u64 overflow, and >20-digit runs.
        for bad_msg in (
            "next revision is ²",
            "next revision is 3²",
            "next revision is 3beta",
            "next revision is 3_0",
            "next revision is 0",
            f"next revision is {u64_max + 1}",
            "next revision is " + ("0" * 20) + "2",
            "next revision is " + ("9" * 5000),
            "patch does not create a new revision",
        ):
            self.assertIsNone(parse(None, bad_msg), f"expected None for {bad_msg[:48]!r}")
        self.assertIsNone(parse({"next_revision": u64_max + 1}, ""))
        self.assertIsNone(parse({"next_revision": True}, ""))

    def test_public_and_internal_function_pool_required_fields_enforced(self) -> None:
        base_pool: dict[str, Any] = {
            "name": "infer",
            "tenant_id": 1,
            "revision": 1,
            "image": "registry.local/infer:v1",
            "queue_object_id": 77,
            "shape_class": 0,
            "cpu_millis": 1000,
            "memory_mib": 512,
            "tier": "spot",
            "runtime": "rvisor",
            "target_concurrency": 2,
            "max_concurrency": 4,
            "min_replicas": 0,
            "max_replicas": 8,
            "buffer_replicas": 0,
            "scaleup_window_ms": 0,
            "scaledown_window_ms": 60000,
            "stale_after_ms": 10000,
            "created_at_unix_ms": 1700000000000,
            "updated_at_unix_ms": 1700000000000,
        }
        rev_entry = {
            "revision": 1,
            "queue_object_id": 77,
            "image": "registry.local/infer:v1",
            "created_at_unix_ms": 1700000000000,
            "current": True,
        }
        missing_next = dict(base_pool, revisions=[rev_entry])
        missing_revs = dict(base_pool, next_revision=2)
        missing_current = dict(base_pool)

        current_payload: dict[str, Any] = {}

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def _reply(self, status: int = 200) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                if length > 0:
                    self.rfile.read(length)
                raw = json.dumps(current_payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:
                self._reply(200)

            def do_POST(self) -> None:
                self._reply(201 if self.path == "/v1/functions" else 200)

            def do_PATCH(self) -> None:
                self._reply(200)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        client = Client(url=f"http://127.0.0.1:{srv.server_address[1]}")
        try:
            for bad_public in (missing_next, missing_revs):
                current_payload = bad_public
                with self.assertRaises(ValueError):
                    client.create_function("infer", 77, image="registry.local/infer:v1")
                with self.assertRaises(ValueError):
                    client.get_function("infer")
                with self.assertRaises(ValueError):
                    client.update_function("infer", min_replicas=1)
                with self.assertRaises(ValueError):
                    client.rollback_function("infer", 1)
                current_payload = {"functions": [bad_public]}
                with self.assertRaises(ValueError):
                    client.list_functions()

            current_payload = {"functions": [missing_current]}
            with self.assertRaises(ValueError):
                client.list_internal_functions()
        finally:
            client.close()
            srv.shutdown()
            srv.server_close()
            t.join(timeout=5.0)

    def test_mock_functions_revisions_status_rollback_retire_scale_and_cron(self) -> None:
        with _MockFunctionsCronServer() as srv:
            client = Client(url=srv.url, api_key="test-key")
            try:
                # Functions CRUD + revisions + max_concurrency
                fn = client.create_function(
                    "infer",
                    77,
                    image="registry.local/infer:v1",
                    tier=JobTier.SPOT,
                    target_concurrency=2,
                    max_concurrency=8,
                    queue_age_target_ms=250,
                )
                self.assertIsInstance(fn, FunctionPool)
                self.assertEqual(fn.name, "infer")
                self.assertEqual(fn.revision, 1)
                self.assertEqual(fn.next_revision, 2)
                self.assertEqual(fn.target_concurrency, 2)
                self.assertEqual(fn.max_concurrency, 8)
                self.assertEqual(fn.queue_object_id, 77)
                self.assertEqual(fn.tier, JobTier.SPOT)
                self.assertEqual(fn.runtime, JobRuntime.RVISOR)
                self.assertEqual(fn.queue_age_target_ms, 250)
                assert fn.revisions is not None
                self.assertEqual(len(fn.revisions), 1)
                self.assertTrue(fn.revisions[0].current)
                self.assertEqual(FunctionPool.from_dict(fn.to_dict()), fn)

                got = client.get_function("infer")
                self.assertEqual(got, fn)

                # Initial status has sample=None.
                st0 = client.get_function_status("infer")
                self.assertEqual(st0.name, "infer")
                self.assertEqual(len(st0.revisions), 1)
                self.assertEqual(st0.revisions[0].revision, 1)
                self.assertTrue(st0.revisions[0].current)
                self.assertEqual(st0.revisions[0].desired, 0)
                self.assertIsNone(st0.revisions[0].sample)

                # Internal scale updates replica counts and queue sample.
                sample = FunctionQueueSample(
                    queued=4,
                    in_flight=1,
                    oldest_queued_age_ms=80,
                    sampled_at_unix_ms=1700000005000,
                )
                scaled = client.scale_internal_function(fn.tenant_id, "infer", 1, 2, sample)
                self.assertIsInstance(scaled, ScaleFunctionResponse)
                self.assertEqual(scaled.revision, 1)
                self.assertEqual(scaled.desired, 2)
                self.assertEqual(scaled.ready, 2)

                st1 = client.get_function_status("infer")
                self.assertEqual(st1.revisions[0].desired, 2)
                self.assertEqual(st1.revisions[0].ready, 2)
                self.assertEqual(st1.revisions[0].sample, sample)

                # Patch with wrong expected_revision -> RevisionConflictError carrying next_revision=2.
                with self.assertRaises(RevisionConflictError) as conflict_ctx:
                    client.update_function(
                        "infer",
                        image="registry.local/infer:v2",
                        queue_object_id=78,
                        expected_revision=5,
                    )
                self.assertEqual(conflict_ctx.exception.status, 409)
                self.assertEqual(conflict_ctx.exception.code, "revision_conflict")
                self.assertEqual(conflict_ctx.exception.next_revision, 2)

                # Scaling-only patch with expected_revision -> RevisionConflictError with next_revision=None.
                with self.assertRaises(RevisionConflictError) as scaling_conflict:
                    client.update_function("infer", min_replicas=1, expected_revision=2)
                self.assertIsNone(scaling_conflict.exception.next_revision)

                # Patch creating rev 2 with matching expected_revision=2 and explicit max_concurrency.
                v2 = client.update_function(
                    "infer",
                    image="registry.local/infer:v2",
                    queue_object_id=78,
                    min_replicas=1,
                    max_replicas=32,
                    max_concurrency=12,
                    queue_age_target_ms=None,
                    expected_revision=2,
                )
                self.assertEqual(v2.revision, 2)
                self.assertEqual(v2.next_revision, 3)
                self.assertEqual(v2.max_concurrency, 12)
                self.assertIsNone(v2.queue_age_target_ms)
                assert v2.revisions is not None
                self.assertEqual([r.revision for r in v2.revisions], [1, 2])
                self.assertEqual([r.current for r in v2.revisions], [False, True])

                # Internal discovery lists current revision first, then remaining ascending.
                internal = client.list_internal_functions()
                self.assertIsInstance(internal, FunctionPoolList)
                self.assertEqual(len(internal.functions), 2)
                self.assertEqual([f.revision for f in internal.functions], [2, 1])
                self.assertEqual([f.current for f in internal.functions], [True, False])
                self.assertIsNone(internal.functions[0].revisions)
                self.assertEqual(internal.functions[1].min_replicas, 0)

                # Rollback to rev 1; next_revision remains 3.
                rolled = client.rollback_function("infer", 1)
                self.assertEqual(rolled.revision, 1)
                self.assertEqual(rolled.next_revision, 3)
                self.assertEqual(rolled.image, "registry.local/infer:v1")
                self.assertEqual(rolled.queue_object_id, 77)

                # Retire non-current rev 2.
                retired = client.retire_function_revision("infer", 2)
                self.assertIsInstance(retired, RetireFunctionRevisionResponse)
                self.assertTrue(retired.deleted)
                self.assertEqual(retired.name, "infer")
                self.assertEqual(retired.revision, 2)
                after_retire = client.get_function("infer")
                assert after_retire.revisions is not None
                self.assertEqual([r.revision for r in after_retire.revisions], [1])

                deleted = client.delete_function("infer")
                self.assertIsInstance(deleted, DeleteFunctionPoolResponse)
                self.assertTrue(deleted.deleted)
                self.assertEqual(deleted.name, "infer")

                with self.assertRaises(NotFoundError):
                    client.get_function("infer")

                # Operator tenant_id=0 works on all query-param function routes.
                op_fn = client.create_function(
                    "op-fn", 901, image="registry.local/op:v1", tenant_id=0
                )
                self.assertEqual(op_fn.tenant_id, 0)
                op_list = client.list_functions(tenant_id=0)
                self.assertEqual([f.name for f in op_list.functions], ["op-fn"])
                self.assertEqual(client.get_function("op-fn", tenant_id=0).tenant_id, 0)
                self.assertEqual(client.get_function_status("op-fn", tenant_id=0).name, "op-fn")
                op_v2 = client.update_function(
                    "op-fn", image="registry.local/op:v2", queue_object_id=902, tenant_id=0
                )
                self.assertEqual(op_v2.revision, 2)
                op_rb = client.rollback_function("op-fn", 1, tenant_id=0)
                self.assertEqual(op_rb.revision, 1)
                op_ret = client.retire_function_revision("op-fn", 2, tenant_id=0)
                self.assertTrue(op_ret.deleted)
                op_del = client.delete_function("op-fn", tenant_id=0)
                self.assertTrue(op_del.deleted)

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

    def test_non_idempotent_mutating_calls_are_not_retried(self) -> None:
        """Create, update, rollback, retire, and scale must not retry on a reused-socket drop."""
        hits: list[str] = []
        accepted = 0
        lock = threading.Lock()
        listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        listener.bind(("127.0.0.1", 0))
        listener.listen(16)
        port = listener.getsockname()[1]
        stop = threading.Event()

        def read_one_request(conn: socket.socket) -> str | None:
            buf = b""
            while b"\r\n\r\n" not in buf:
                chunk = conn.recv(4096)
                if not chunk:
                    return None
                buf += chunk
            head, body = buf.split(b"\r\n\r\n", 1)
            lines = head.decode("latin-1", "replace").split("\r\n")
            content_len = 0
            for line in lines[1:]:
                if line.lower().startswith("content-length:"):
                    content_len = int(line.split(":", 1)[1].strip())
            while len(body) < content_len:
                chunk = conn.recv(4096)
                if not chunk:
                    break
                body += chunk
            return lines[0]

        def send_keep_alive(conn: socket.socket, payload: bytes) -> None:
            conn.sendall(
                b"HTTP/1.1 200 OK\r\n"
                b"Content-Type: application/json\r\n"
                b"Connection: keep-alive\r\n"
                + f"Content-Length: {len(payload)}\r\n\r\n".encode("ascii")
                + payload
            )

        def handle_conn(conn: socket.socket) -> None:
            with conn:
                conn.settimeout(2.0)
                first = read_one_request(conn)
                if first is None:
                    return
                if first.startswith("GET /healthz "):
                    send_keep_alive(conn, b'{"status":"ok"}')
                    second = read_one_request(conn)
                    if second is not None:
                        with lock:
                            hits.append(second)
                    # Drop the reused keep-alive socket without replying.
                    return
                with lock:
                    hits.append(first)
                if first.startswith("GET /v1/functions "):
                    send_keep_alive(conn, b'{"functions":[]}')

        def serve() -> None:
            nonlocal accepted
            listener.settimeout(0.1)
            while not stop.is_set():
                try:
                    conn, _ = listener.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break
                with lock:
                    accepted += 1
                threading.Thread(target=handle_conn, args=(conn,), daemon=True).start()

        t = threading.Thread(target=serve, daemon=True)
        t.start()
        try:
            client = Client(url=f"http://127.0.0.1:{port}", api_key="k")
            try:
                sample = FunctionQueueSample(
                    queued=1, in_flight=0, oldest_queued_age_ms=10, sampled_at_unix_ms=100
                )
                for label, action in (
                    ("create", lambda: client.create_function("infer", 77, image="img:v1")),
                    ("update", lambda: client.update_function("infer", min_replicas=1)),
                    ("rollback", lambda: client.rollback_function("infer", 1)),
                    ("retire", lambda: client.retire_function_revision("infer", 1)),
                    ("scale", lambda: client.scale_internal_function(1, "infer", 1, 1, sample)),
                ):
                    with lock:
                        hits.clear()
                    # Prime the pool with one keep-alive response so the next request reuses the socket.
                    self.assertEqual(client.health().status, "ok")
                    with lock:
                        conns_after_prime = accepted
                    with self.assertRaises(TransportError, msg=f"{label} must fail on reused-socket drop"):
                        action()
                    with lock:
                        self.assertEqual(
                            len(hits), 1, f"{label}: expected single attempt, saw {hits}"
                        )
                        self.assertEqual(
                            accepted,
                            conns_after_prime,
                            f"{label}: expected reused socket with no retry reconnect",
                        )

                # Control check: an idempotent GET on the same reused-socket drop DOES retry once.
                with lock:
                    hits.clear()
                self.assertEqual(client.health().status, "ok")
                with lock:
                    conns_after_prime = accepted
                self.assertEqual(client.list_functions().functions, ())
                with lock:
                    self.assertEqual(len(hits), 2, f"expected GET retry, saw {hits}")
                    self.assertEqual(accepted, conns_after_prime + 1)
            finally:
                client.close()
        finally:
            stop.set()
            listener.close()
            t.join(timeout=2.0)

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
                        target_concurrency=2,
                        max_concurrency=6,
                        queue_age_target_ms=300,
                    )
                    self.assertEqual(fn.name, "py-infer")
                    self.assertEqual(fn.revision, 1)
                    self.assertEqual(fn.next_revision, 2)
                    self.assertEqual(fn.max_concurrency, 6)
                    self.assertEqual(fn.queue_age_target_ms, 300)

                    status = client.get_function_status("py-infer")
                    self.assertEqual(len(status.revisions), 1)
                    self.assertIsNone(status.revisions[0].sample)

                    with self.assertRaises(RevisionConflictError) as conflict_ctx:
                        client.update_function(
                            "py-infer",
                            image="registry.local/py:v2",
                            queue_object_id=502,
                            expected_revision=9,
                        )
                    self.assertEqual(conflict_ctx.exception.next_revision, 2)

                    v2 = client.update_function(
                        "py-infer",
                        image="registry.local/py:v2",
                        queue_object_id=502,
                        queue_age_target_ms=None,
                        expected_revision=2,
                    )
                    self.assertEqual(v2.revision, 2)
                    self.assertIsNone(v2.queue_age_target_ms)

                    internal = client.list_internal_functions()
                    self.assertEqual(
                        [(f.name, f.revision, f.current) for f in internal.functions],
                        [("py-infer", 2, True), ("py-infer", 1, False)],
                    )

                    rolled = client.rollback_function("py-infer", 1)
                    self.assertEqual(rolled.revision, 1)

                    retired = client.retire_function_revision("py-infer", 2)
                    self.assertTrue(retired.deleted)
                    self.assertEqual(retired.revision, 2)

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
