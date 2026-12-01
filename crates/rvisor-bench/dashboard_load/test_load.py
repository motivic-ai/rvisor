"""Unit and in-process fake-API tests for dashboard_load (load.py and report.py)."""

from __future__ import annotations

import http.server
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable
import unittest
from unittest import mock
import urllib.parse

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

import load as load_mod
import report as report_mod


def _dashboard_threads() -> list[threading.Thread]:
    return [t for t in threading.enumerate() if t.name.startswith("dashboard-")]


class _FakeApiState:
    def __init__(
        self,
        *,
        api_key: str = "test-bearer-key",
        inject_duplicate_id: bool = False,
        inject_duplicate_exited_id: bool = False,
        inject_drop_live_id: bool = False,
        workers_403: bool = False,
        list_status_override: int | None = None,
        list_raw_body_override: bytes | None = None,
        chunked: bool = False,
        drop_on_list_calls: set[int] | None = None,
        create_failures: list[str] | None = None,
        terminate_failures: list[str] | None = None,
        slow_list_delay_s: float = 0.0,
        create_delay_s: float = 0.0,
        terminate_delay_s: float = 0.0,
        on_create: Callable[[str | None, str | None], None] | None = None,
        on_terminate: Callable[[str], None] | None = None,
        on_list: Callable[[int], None] | None = None,
        on_workers: Callable[[int], None] | None = None,
        on_detail: Callable[[str], None] | None = None,
    ) -> None:
        self.api_key = api_key
        self.inject_duplicate_id = inject_duplicate_id
        self.inject_duplicate_exited_id = inject_duplicate_exited_id
        self.inject_drop_live_id = inject_drop_live_id
        self.workers_403 = workers_403
        self.list_status_override = list_status_override
        self.list_raw_body_override = list_raw_body_override
        self.chunked = chunked
        self.drop_on_list_calls = set(drop_on_list_calls or ())
        self.create_failures = list(create_failures or [])
        self.terminate_failures = list(terminate_failures or [])
        self.slow_list_delay_s = slow_list_delay_s
        self.create_delay_s = create_delay_s
        self.terminate_delay_s = terminate_delay_s
        self.on_create = on_create
        self.on_terminate = on_terminate
        self.on_list = on_list
        self.on_workers = on_workers
        self.on_detail = on_detail

        self.lock = threading.Lock()
        self.next_seq = 1
        self.jobs: dict[str, dict[str, Any]] = {}
        self.request_id_map: dict[str, str] = {}
        self.create_request_ids: list[str | None] = []
        self.create_idempotency_keys: list[str | None] = []
        self.sent_wire_bytes: dict[str, list[int]] = {}
        self.event_trace: list[tuple[str, Any]] = []
        self.workers_hits = 0
        self.list_hits = 0
        self.detail_hits = 0
        self._gates: list[threading.Event] = []

    def register_gate(self, ev: threading.Event) -> threading.Event:
        with self.lock:
            self._gates.append(ev)
        return ev

    def release_all_gates(self) -> None:
        with self.lock:
            gates = list(self._gates)
        for ev in gates:
            ev.set()

    def record_event(self, kind: str, detail: Any) -> None:
        with self.lock:
            self.event_trace.append((kind, detail))

    def live_ids(self) -> list[str]:
        with self.lock:
            return [jid for jid, job in self.jobs.items() if job["state"] != "exited"]

    def live_count(self) -> int:
        return len(self.live_ids())

    def record_wire(self, path: str, nbytes: int) -> None:
        with self.lock:
            self.sent_wire_bytes.setdefault(path, []).append(nbytes)


def _make_handler(state: _FakeApiState) -> type[http.server.BaseHTTPRequestHandler]:
    class _Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, _fmt: str, *_args: Any) -> None:
            return

        def _send_raw(
            self,
            status: int,
            reason: str,
            body: bytes,
            *,
            record_path: str | None = None,
            use_chunked: bool = False,
        ) -> None:
            conn_hdr = "close" if self.close_connection else "keep-alive"
            if use_chunked:
                mid = max(1, len(body) // 2)
                parts = [body[:mid], body[mid:]] if len(body) > 1 else ([body] if body else [])
                wire_body = b"".join(f"{len(p):x}\r\n".encode("ascii") + p + b"\r\n" for p in parts)
                wire_body += b"0\r\n\r\n"
                head = (
                    f"HTTP/1.1 {status} {reason}\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Transfer-Encoding: chunked\r\n"
                    f"Connection: {conn_hdr}\r\n"
                    f"\r\n"
                ).encode("ascii")
                raw = head + wire_body
            else:
                raw = (
                    f"HTTP/1.1 {status} {reason}\r\n"
                    f"Content-Type: application/json\r\n"
                    f"Content-Length: {len(body)}\r\n"
                    f"Connection: {conn_hdr}\r\n"
                    f"\r\n"
                ).encode("ascii") + body
            if record_path is not None:
                state.record_wire(record_path, len(raw))
            self.wfile.write(raw)
            self.wfile.flush()

        def _send_json(
            self,
            status: int,
            reason: str,
            payload: dict[str, Any],
            *,
            record_path: str | None = None,
        ) -> None:
            body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
            self._send_raw(
                status,
                reason,
                body,
                record_path=record_path,
                use_chunked=(state.chunked and record_path is not None),
            )

        def _check_auth(self) -> bool:
            if self.headers.get("Authorization") != f"Bearer {state.api_key}":
                self.close_connection = True
                self._send_json(
                    401,
                    "Unauthorized",
                    {"error": "unauthorized", "message": "invalid or missing bearer key"},
                )
                return False
            return True

        def _read_json_body(self) -> dict[str, Any]:
            length = int(self.headers.get("Content-Length", "0") or "0")
            raw = self.rfile.read(length) if length > 0 else b""
            return json.loads(raw.decode("utf-8")) if raw.strip() else {}

        def do_POST(self) -> None:
            if not self._check_auth():
                return
            path = urllib.parse.urlsplit(self.path).path
            if path == "/v1/sandboxes":
                body = self._read_json_body()
                req_id = body.get("request_id")
                idem_key = self.headers.get("Idempotency-Key")
                with state.lock:
                    state.create_request_ids.append(req_id if isinstance(req_id, str) else None)
                    state.create_idempotency_keys.append(idem_key)
                    fault = state.create_failures.pop(0) if state.create_failures else None
                if fault == "401":
                    if state.on_create is not None:
                        state.on_create(req_id if isinstance(req_id, str) else None, fault)
                    self._send_json(
                        401,
                        "Unauthorized",
                        {"error": "unauthorized", "message": "injected 401 on create"},
                    )
                    return
                if fault == "503":
                    if state.on_create is not None:
                        state.on_create(req_id if isinstance(req_id, str) else None, fault)
                    self._send_json(
                        503,
                        "Service Unavailable",
                        {"error": "log_unavailable", "message": "log temporarily unavailable"},
                    )
                    return
                if fault == "drop":
                    if state.on_create is not None:
                        state.on_create(req_id if isinstance(req_id, str) else None, fault)
                    self.close_connection = True
                    return
                if state.create_delay_s > 0.0:
                    time.sleep(state.create_delay_s / 2.0)
                with state.lock:
                    if isinstance(req_id, str) and req_id in state.request_id_map:
                        job = dict(state.jobs[state.request_id_map[req_id]])
                    else:
                        jid = f"0:{state.next_seq}"
                        state.next_seq += 1
                        job = {
                            "job_id": jid,
                            "state": "running",
                            "runtime": "rvisor",
                            "worker_id": 1,
                            "attempt": 1,
                            "epoch": 1,
                            "tier": str(body.get("tier", "on_demand")),
                            "tenant_id": 1,
                        }
                        state.jobs[jid] = job
                        if isinstance(req_id, str):
                            state.request_id_map[req_id] = jid
                if fault == "drop_after_commit":
                    if state.on_create is not None:
                        state.on_create(req_id if isinstance(req_id, str) else None, fault)
                    self.close_connection = True
                    return
                if state.on_create is not None:
                    state.on_create(req_id if isinstance(req_id, str) else None, fault)
                if state.create_delay_s > 0.0:
                    time.sleep(state.create_delay_s / 2.0)
                self._send_json(201, "Created", job)
                return

            if path.startswith("/v1/sandboxes/") and path.endswith("/terminate"):
                _ = self._read_json_body()
                jid = path[len("/v1/sandboxes/") : -len("/terminate")]
                with state.lock:
                    tfault = state.terminate_failures.pop(0) if state.terminate_failures else None
                if tfault == "401":
                    self._send_json(
                        401,
                        "Unauthorized",
                        {"error": "unauthorized", "message": "injected 401 on terminate"},
                    )
                    return
                if tfault == "503":
                    self._send_json(
                        503,
                        "Service Unavailable",
                        {"error": "log_unavailable", "message": "injected 503 on terminate"},
                    )
                    return
                if tfault == "drop":
                    self.close_connection = True
                    return
                if state.on_terminate is not None:
                    state.on_terminate(jid)
                with state.lock:
                    job = state.jobs.get(jid)
                    if job is None:
                        self._send_json(
                            404,
                            "Not Found",
                            {"error": "not_found", "message": f"sandbox {jid} not found"},
                        )
                        return
                    already = job["state"] == "exited"
                    job["state"] = "exited"
                    job["exit"] = {
                        "reason": "terminated",
                        "exit_code": 0,
                        "exited_at_unix_ms": 0,
                        "exit_count": 1,
                    }
                if state.terminate_delay_s > 0.0:
                    time.sleep(state.terminate_delay_s)
                self._send_json(
                    200,
                    "OK",
                    {"job_id": jid, "status": "already_exited" if already else "delivered"},
                )
                return

            self._send_json(404, "Not Found", {"error": "not_found", "message": "unknown route"})

        def do_GET(self) -> None:
            if not self._check_auth():
                return
            path = urllib.parse.urlsplit(self.path).path

            if path == "/v1/frontend/sandboxes":
                with state.lock:
                    state.list_hits += 1
                    hit_no = state.list_hits
                    state.event_trace.append(("list", hit_no))
                if hit_no in state.drop_on_list_calls:
                    self.close_connection = True
                    return
                if state.on_list is not None:
                    state.on_list(hit_no)
                if state.slow_list_delay_s > 0.0:
                    time.sleep(state.slow_list_delay_s)
                if state.list_status_override is not None:
                    self._send_json(
                        state.list_status_override,
                        "Error",
                        {"error": "injected_error"},
                        record_path=path,
                    )
                    return
                if state.list_raw_body_override is not None:
                    self._send_raw(200, "OK", state.list_raw_body_override, record_path=path)
                    return
                with state.lock:
                    items = [dict(j) for j in state.jobs.values()]
                if state.inject_drop_live_id:
                    for idx, item in enumerate(items):
                        if item["state"] != "exited":
                            items.pop(idx)
                            break
                if state.inject_duplicate_id:
                    for item in items:
                        if item["state"] != "exited":
                            items.append(dict(item))
                            break
                if state.inject_duplicate_exited_id:
                    for item in items:
                        if item["state"] == "exited":
                            items.append(dict(item))
                            break
                running = sum(1 for i in items if i["state"] == "running")
                exited = sum(1 for i in items if i["state"] == "exited")
                payload = {
                    "surface": "frontend_readonly_v1",
                    "sandboxes": items,
                    "summary": {
                        "total": len(items),
                        "pending": 0,
                        "placed": 0,
                        "running": running,
                        "exited": exited,
                        "shard_count": 1,
                    },
                }
                self._send_json(200, "OK", payload, record_path=path)
                return

            if path.startswith("/v1/frontend/sandboxes/"):
                jid = path[len("/v1/frontend/sandboxes/") :]
                with state.lock:
                    state.detail_hits += 1
                    state.event_trace.append(("detail", jid))
                    job = state.jobs.get(jid)
                    snap = dict(job) if job is not None else None
                if state.on_detail is not None:
                    state.on_detail(jid)
                if snap is None:
                    self._send_json(
                        404,
                        "Not Found",
                        {"error": "not_found", "message": f"sandbox {jid} not found"},
                        record_path=path,
                    )
                    return
                snap["surface"] = "frontend_readonly_v1"
                snap["cpu_millis"] = 1000
                snap["memory_mib"] = 256
                self._send_json(200, "OK", snap, record_path=path)
                return

            if path == "/v1/frontend/workers":
                with state.lock:
                    state.workers_hits += 1
                    wh = state.workers_hits
                    state.event_trace.append(("workers", wh))
                    active = sum(1 for j in state.jobs.values() if j["state"] != "exited")
                if state.on_workers is not None:
                    state.on_workers(wh)
                if state.workers_403:
                    self._send_json(
                        403,
                        "Forbidden",
                        {"error": "forbidden", "message": "tenant API keys cannot list workers"},
                        record_path=path,
                    )
                    return
                payload = {
                    "surface": "frontend_readonly_v1",
                    "workers": [
                        {
                            "worker_id": 1,
                            "state": "ready",
                            "endpoint": "127.0.0.1:0",
                            "arch": "arm64",
                            "reclaimable": False,
                            "draining": False,
                            "cpu_millis_total": 64000,
                            "cpu_millis_available": 63000,
                            "memory_mib_total": 65536,
                            "memory_mib_available": 65280,
                            "active_sandboxes": active,
                            "lease_term": 1,
                        }
                    ],
                    "summary": {"total": 1, "ready": 1, "draining": 0, "reclaimable": 0},
                }
                self._send_json(200, "OK", payload, record_path=path)
                return

            self._send_json(
                404, "Not Found", {"error": "not_found", "message": "unknown frontend route"}
            )

    return _Handler


class _FakeApiServer:
    def __init__(self, state: _FakeApiState) -> None:
        self.state = state
        self._srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(state))
        self._srv.daemon_threads = False
        self._srv.block_on_close = True
        self.port = self._srv.server_port
        self.url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(
            target=self._srv.serve_forever,
            kwargs={"poll_interval": 0.01},
            name="fake-api-server",
            daemon=False,
        )
        self._stopped_accepting = False
        self._closed = False
        self._ctl_lock = threading.Lock()

    def __enter__(self) -> _FakeApiServer:
        self._thread.start()
        return self

    def stop_accepting(self) -> None:
        """Stop accepting new connections and close the listening socket immediately."""
        with self._ctl_lock:
            if self._stopped_accepting:
                return
            self._stopped_accepting = True
        self._srv.shutdown()
        self._srv.socket.close()

    def close(self) -> None:
        self.state.release_all_gates()
        self.stop_accepting()
        with self._ctl_lock:
            if self._closed:
                return
            self._closed = True
        self._srv.server_close()
        self._thread.join(timeout=5.0)

    def __exit__(self, *_exc: Any) -> None:
        self.close()


def _read_jsonl(path: Path) -> list[dict[str, Any]]:
    with open(path, "r", encoding="utf-8") as fh:
        return [json.loads(line) for line in fh if line.strip()]


def _with_env(updates: dict[str, str | None]) -> Any:
    class _EnvCtx:
        def __enter__(self) -> None:
            self._saved = {k: os.environ.get(k) for k in updates}
            for k, v in updates.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

        def __exit__(self, *_exc: Any) -> None:
            for k, v in self._saved.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

    return _EnvCtx()


class DashboardLoadTests(unittest.TestCase):
    def test_wrong_bearer_key_fails_cleanly_and_401_not_counted_as_success(self) -> None:
        state = _FakeApiState(api_key="secret-123")
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            # 1. With resources > 0: seeding fails immediately with 401 (no retries).
            out1 = Path(tmp) / "auth_seed.jsonl"
            cfg1 = load_mod.LoadConfig(out=str(out1), resources=2, viewers=1, duration=0.2)
            with self.assertRaises(Exception) as ctx:
                load_mod.run_load(cfg1, api_url=srv.url, api_key="wrong-key")
            self.assertEqual(getattr(ctx.exception, "status", None), 401)
            self.assertEqual(state.live_count(), 0)
            comp1 = [r for r in _read_jsonl(out1) if r["type"] == "complete"][0]
            self.assertEqual(comp1["seed_retries"], 0)
            self.assertGreaterEqual(comp1["seed_failures"], 1)
            self.assertTrue(comp1["cleanup_all_terminated"])

            # 2. Through main() with resources=0: viewers hit 401, main returns non-zero,
            #    no sandbox is left, and every 401 is counted as an error (0 successful reads).
            out2 = Path(tmp) / "auth_view.jsonl"
            env = {
                "RVISOR_API_URL": srv.url,
                "RVISOR_API_KEY": "wrong-key",
                "RVISOR_API_KEY_FILE": None,
                "RVISOR_RPC_URL": None,
            }
            with _with_env(env):
                rc = load_mod.main(
                    [
                        "--out",
                        str(out2),
                        "--resources",
                        "0",
                        "--viewers",
                        "1",
                        "--duration",
                        "0.25",
                        "--interval",
                        "0.02",
                        "--detail-per-poll",
                        "0",
                    ]
                )
            self.assertNotEqual(rc, 0)
            self.assertEqual(state.live_count(), 0)
            records2 = _read_jsonl(out2)
            reqs = [r for r in records2 if r["type"] == "request"]
            self.assertGreater(len(reqs), 0)
            self.assertTrue(all(r["status"] == 401 and r["error"] == "http_401" for r in reqs))
            list_reqs = [r for r in reqs if r["route"] == "sandboxes_list"]
            self.assertTrue(all(r["checked"] is False for r in list_reqs))
            summary = report_mod.summarize_file(out2)
            self.assertEqual(summary.list_reads_checked, 0)
            for rs in summary.routes:
                self.assertEqual(rs.errors, rs.n)

    def test_seed_history_cleanup_exact_wire_bytes_and_chunked(self) -> None:
        for chunked in (False, True):
            with self.subTest(chunked=chunked):
                state = _FakeApiState(api_key="key-ok", chunked=chunked)
                with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / "run.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=6,
                        history=4,
                        viewers=2,
                        duration=0.25,
                        interval=0.02,
                        detail_per_poll=2,
                        seed=42,
                    )
                    complete = load_mod.run_load(cfg, api_url=srv.url, api_key="key-ok")

                    self.assertEqual(state.live_count(), 0)
                    self.assertTrue(complete["cleanup_all_terminated"])
                    self.assertEqual(complete["cleanup_in_doubt"], 0)
                    self.assertFalse(complete["interrupted"])
                    self.assertIsNone(complete["signal"])
                    self.assertIsInstance(complete["dropped_polls"], int)
                    self.assertEqual(complete["seeded_count"], 6)
                    self.assertEqual(complete["history_created"], 4)
                    self.assertEqual(complete["history_terminated"], 4)
                    self.assertEqual(complete["first_list_exited_entries"], 4)
                    self.assertEqual(complete["cleanup_created_total"], 10)
                    self.assertEqual(complete["cleanup_terminated_total"], 10)
                    self.assertGreater(complete["window_s"], 0.0)
                    self.assertGreaterEqual(complete["harness_cpu_s"], 0.0)

                    records = _read_jsonl(out)
                    meta = [r for r in records if r["type"] == "meta"][0]
                    self.assertNotIn("api_key", json.dumps(meta))
                    self.assertNotIn("seed", meta)
                    self.assertEqual(meta["args"]["seed"], 42)
                    self.assertTrue(meta["utc_start"].endswith("Z"))
                    self.assertEqual([r for r in records if r["type"] == "violation"], [])

                    reqs = [r for r in records if r["type"] == "request"]
                    self.assertGreater(len(reqs), 0)
                    recorded_by_path: dict[str, list[int]] = {}
                    for r in reqs:
                        recorded_by_path.setdefault(r["path"], []).append(r["bytes"])
                        if r["route"] == "sandboxes_list":
                            self.assertIn("intended_send_s", r)
                            self.assertIn("lateness_s", r)
                            self.assertIn("intended_latency_s", r)
                            self.assertNotIn("poll_offset_s", r)
                        else:
                            self.assertIn("poll_offset_s", r)
                            self.assertNotIn("intended_send_s", r)
                            self.assertNotIn("lateness_s", r)
                            self.assertNotIn("intended_latency_s", r)
                    for path, sent_list in state.sent_wire_bytes.items():
                        self.assertEqual(sorted(recorded_by_path.get(path, [])), sorted(sent_list))

                    rendered = report_mod.format_report(report_mod.summarize_file(out))
                    self.assertIn("list send lateness ms p50=", rendered)
                    self.assertNotIn("harness: list send lateness", rendered)
                    self.assertIn(f"dropped_polls: {complete['dropped_polls']}", rendered)
                    self.assertIn("harness: cpu ", rendered)
                    self.assertIn("% of one core)", rendered)
                    self.assertIn("seeding: retries=0 failures=0", rendered)
                    self.assertIn("in_doubt=0", rendered)
                    for line in rendered.splitlines():
                        if line.startswith(("workers_list ", "sandbox_detail ")):
                            cells = line.split()
                            self.assertEqual(cells[7:11], ["-", "-", "-", "-"])

    def test_viewer_connection_error_no_silent_retry(self) -> None:
        # 2nd GET /v1/frontend/sandboxes drops the keep-alive connection; must record 1 error,
        # never retry silently, and the 3rd GET must open a fresh connection and succeed.
        state = _FakeApiState(api_key="k", drop_on_list_calls={2})
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "drop.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=2,
                viewers=1,
                duration=0.3,
                interval=0.02,
                detail_per_poll=0,
                seed=1,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            records = _read_jsonl(out)
            lists = [r for r in records if r.get("route") == "sandboxes_list"]
            lists.sort(key=lambda r: r["poll"])
            self.assertGreaterEqual(len(lists), 3)
            self.assertEqual(lists[0]["status"], 200)
            self.assertIsNone(lists[0]["error"])
            self.assertTrue(lists[0]["checked"])

            self.assertEqual(lists[1]["status"], 0)
            self.assertIsNotNone(lists[1]["error"])
            self.assertFalse(lists[1]["checked"])
            self.assertGreaterEqual(lists[1]["done_s"], lists[1]["actual_send_s"])

            self.assertEqual(lists[2]["status"], 200)
            self.assertIsNone(lists[2]["error"])
            self.assertTrue(lists[2]["checked"])

    def test_poll_parses_list_after_dependent_requests(self) -> None:
        state = _FakeApiState(api_key="k")
        check_times: list[float] = []
        orig_check = load_mod.check_list_consistency

        def _spy_check(sandboxes: Any, required_live: Any) -> Any:
            state.record_event("check", len(check_times))
            check_times.append(time.monotonic())
            return orig_check(sandboxes, required_live)

        with (
            _FakeApiServer(state) as srv,
            tempfile.TemporaryDirectory() as tmp,
            mock.patch.object(load_mod, "check_list_consistency", side_effect=_spy_check),
        ):
            out = Path(tmp) / "order.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=3,
                viewers=1,
                duration=0.3,
                interval=0.02,
                detail_per_poll=2,
                seed=2,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            records = _read_jsonl(out)
            reqs = [r for r in records if r["type"] == "request"]
            polls = sorted({r["poll"] for r in reqs})
            self.assertEqual(len(check_times), len(polls))
            # At least 2 polls must have executed all 3 dependent requests (1 workers + 2 detail);
            # a poll straddling window_end may legitimately skip dependent requests once stop_event sets.
            polls_with_full_deps = 0
            for idx, poll_no in enumerate(polls):
                deps = [r for r in reqs if r["poll"] == poll_no and r["route"] != "sandboxes_list"]
                if len(deps) == 3:
                    polls_with_full_deps += 1
                if deps:
                    last_dep_done = max(r["done_s"] for r in deps)
                    self.assertGreaterEqual(check_times[idx], last_dep_done)
            self.assertGreaterEqual(polls_with_full_deps, 2)

            # Verify causal event order in server trace: every full poll runs
            # list -> workers -> detail -> detail -> check with no check interleaved earlier.
            trace = [kind for kind, _ in state.event_trace]
            full_patterns = 0
            i = 0
            while i < len(trace):
                if trace[i] == "list":
                    j = i + 1
                    while j < len(trace) and trace[j] != "check":
                        j += 1
                    self.assertLess(j, len(trace))
                    between = trace[i + 1 : j]
                    if between == ["workers", "detail", "detail"]:
                        full_patterns += 1
                    i = j + 1
                else:
                    self.fail(f"unexpected event outside list..check block: {trace[i]!r} in {trace!r}")
            self.assertGreaterEqual(full_patterns, 2)

    def test_checked_false_on_failed_or_malformed_list_reads(self) -> None:
        cases = [
            ("http_500", {"list_status_override": 500}),
            ("bad_json", {"list_raw_body_override": b"not-json{"}),
            ("missing_list", {"list_raw_body_override": b'{"surface":"frontend_readonly_v1"}'}),
        ]
        for label, kwargs in cases:
            with self.subTest(case=label):
                state = _FakeApiState(api_key="k", **kwargs)
                with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / f"{label}.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=2,
                        viewers=1,
                        duration=0.25,
                        interval=0.02,
                        detail_per_poll=0,
                    )
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                    self.assertEqual(state.live_count(), 0)
                    lists = [r for r in _read_jsonl(out) if r.get("route") == "sandboxes_list"]
                    self.assertGreater(len(lists), 0)
                    self.assertTrue(all(r["checked"] is False and r["error"] is not None for r in lists))
                    summary = report_mod.summarize_file(out)
                    self.assertEqual(summary.list_reads_checked, 0)
                    list_rs = [r for r in summary.routes if r.route == "sandboxes_list"][0]
                    self.assertEqual(list_rs.errors, list_rs.n)

    def test_thread_start_failure_and_keyboard_interrupt_cleanup(self) -> None:
        # 1. Thread.start fails after churn workers started and before scheduler starts.
        state1 = _FakeApiState(api_key="k")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "start_fail.jsonl"
            started: list[threading.Thread] = []
            with _FakeApiServer(state1) as srv:
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=4,
                    viewers=2,
                    duration=2.0,
                    interval=0.1,
                    event_rate=10.0,
                    churn_concurrency=2,
                    seed=5,
                )
                orig_start = threading.Thread.start

                def _flaky_start(self_t: threading.Thread) -> None:
                    if self_t.name == "dashboard-churn-sched":
                        raise RuntimeError("injected thread start failure")
                    if self_t.name.startswith("dashboard-churn-"):
                        started.append(self_t)
                    orig_start(self_t)

                with mock.patch.object(threading.Thread, "start", _flaky_start):
                    with self.assertRaisesRegex(RuntimeError, "injected thread start failure"):
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k")

                self.assertEqual(len(started), 2)
                self.assertTrue(all(not t.is_alive() for t in started))
                self.assertEqual(state1.live_count(), 0)
                self.assertEqual(_dashboard_threads(), [])
            comp = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp["cleanup_all_terminated"])

        # 2. KeyboardInterrupt in main thread during the measurement window (gated on first list hit).
        first_list_seen = threading.Event()
        state2 = _FakeApiState(api_key="k", on_list=lambda _hit: first_list_seen.set())
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "sigint.jsonl"
            with _FakeApiServer(state2) as srv:
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=4,
                    viewers=2,
                    duration=10.0,
                    interval=0.05,
                    event_rate=10.0,
                    churn_concurrency=2,
                    seed=6,
                )
                orig_wait = load_mod._wait_until

                def _interrupt_main(target_s: float, stop_ev: threading.Event) -> bool:
                    if threading.current_thread() is threading.main_thread():
                        self.assertTrue(first_list_seen.wait(timeout=5.0))
                        raise KeyboardInterrupt()
                    return orig_wait(target_s, stop_ev)

                with mock.patch.object(load_mod, "_wait_until", side_effect=_interrupt_main):
                    with self.assertRaises(KeyboardInterrupt):
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k")

                self.assertEqual(state2.live_count(), 0)
                self.assertEqual(_dashboard_threads(), [])
            comp2 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp2["cleanup_all_terminated"])
            self.assertTrue(comp2["interrupted"])
            self.assertEqual(comp2["signal"], "SIGINT")
            self.assertIn("KeyboardInterrupt", comp2["error"])

        # 3. Joining raises, yet cleanup of created sandboxes still runs.
        state3 = _FakeApiState(api_key="k")
        with _FakeApiServer(state3) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "join_fail.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=3,
                viewers=1,
                duration=0.2,
                interval=0.02,
                detail_per_poll=0,
            )
            orig_join = threading.Thread.join
            raised_once = False
            deferred: list[threading.Thread] = []

            def _flaky_join(self_t: threading.Thread, timeout: float | None = None) -> None:
                nonlocal raised_once
                if not raised_once and self_t.name.startswith("dashboard-viewer-"):
                    raised_once = True
                    deferred.append(self_t)
                    raise RuntimeError("injected join failure")
                orig_join(self_t, timeout=timeout)

            try:
                with mock.patch.object(threading.Thread, "join", _flaky_join):
                    with self.assertRaisesRegex(RuntimeError, "injected join failure"):
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            finally:
                for t in deferred:
                    orig_join(t, timeout=5.0)

            self.assertEqual(state3.live_count(), 0)
            self.assertEqual(_dashboard_threads(), [])
            comp3 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp3["cleanup_all_terminated"])

    def test_cleanup_on_midway_exception(self) -> None:
        state = _FakeApiState(api_key="key-err")

        def _boom(phase: str) -> None:
            if phase == "after_seed":
                raise RuntimeError("injected midway failure")

        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "fail.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=8,
                history=2,
                viewers=1,
                duration=1.0,
                interval=0.2,
                seed=7,
            )
            with self.assertRaisesRegex(RuntimeError, "injected midway failure"):
                load_mod.run_load(cfg, api_url=srv.url, api_key="key-err", on_phase=_boom)

            self.assertEqual(state.live_count(), 0)
            self.assertEqual(_dashboard_threads(), [])
            comp = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp["cleanup_all_terminated"])
            self.assertEqual(comp["cleanup_created_total"], 10)
            self.assertEqual(comp["cleanup_terminated_total"], 10)
            self.assertIn("injected midway failure", comp["error"])

    def test_duplicate_live_exited_and_missing_violations(self) -> None:
        cases = [
            ("live_dup", {"inject_duplicate_id": True}, 0, "duplicate"),
            ("exited_dup", {"inject_duplicate_exited_id": True}, 2, "duplicate"),
            ("missing_live", {"inject_drop_live_id": True}, 0, "missing"),
        ]
        for label, state_kwargs, hist, expected_kind in cases:
            with self.subTest(case=label):
                state = _FakeApiState(api_key="k", **state_kwargs)
                with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / f"{label}.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=4,
                        history=hist,
                        viewers=1,
                        duration=0.25,
                        interval=0.02,
                        detail_per_poll=0,
                        seed=3,
                    )
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                    self.assertEqual(state.live_count(), 0)
                    violations = [r for r in _read_jsonl(out) if r["type"] == "violation"]
                    self.assertGreater(len(violations), 0)
                    self.assertTrue(all(v["kind"] == expected_kind for v in violations))
                    if expected_kind == "duplicate":
                        self.assertTrue(all(v["count"] == 2 for v in violations))

    def test_check_viewers_limits_parsing_and_report_shows_lateness(self) -> None:
        state = _FakeApiState(api_key="k", inject_duplicate_id=True)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "unchecked.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=4,
                viewers=2,
                check_viewers=1,
                duration=0.25,
                interval=0.02,
                detail_per_poll=0,
                seed=3,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            records = _read_jsonl(out)
            lists = [r for r in records if r.get("route") == "sandboxes_list"]
            self.assertTrue(all(r["checked"] == (r["viewer"] == 0) for r in lists))
            self.assertTrue(any(not r["checked"] for r in lists))
            violations = [r for r in records if r["type"] == "violation"]
            self.assertGreater(len(violations), 0)
            self.assertTrue(all(v["viewer"] == 0 for v in violations))
            text = report_mod.format_report(report_mod.summarize_file(out))
            checked = sum(1 for r in lists if r["checked"])
            self.assertIn(f"list reads checked={checked}", text)
            self.assertIn("list send lateness ms p50=", text)
            self.assertNotIn("harness: list send lateness", text)

    def test_in_flux_ids_not_reported_under_churn(self) -> None:
        state = _FakeApiState(api_key="k", create_delay_s=0.03, terminate_delay_s=0.03)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "flux.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=6,
                viewers=2,
                duration=0.4,
                interval=0.03,
                detail_per_poll=1,
                event_rate=20.0,
                burst_factor=2.0,
                burst_seconds=0.15,
                seed=9,
            )
            complete = load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            self.assertTrue(complete["cleanup_all_terminated"])
            self.assertGreater(complete["churn_succeeded_events"], 0)
            self.assertEqual([r for r in _read_jsonl(out) if r["type"] == "violation"], [])

        tracker = load_mod.LifecycleTracker()
        t_create_before = tracker.record_created_live("0:1")
        req_send = t_create_before + 0.01
        resp_done = req_send + 0.02
        tracker._active_windows["0:2"] = [req_send + 0.005, None]
        tracker._active_windows["0:3"] = [t_create_before, req_send + 0.01]
        tracker._active_windows["0:4"] = [t_create_before, resp_done + 0.01]
        req_ids = set(tracker.required_live_ids(req_send, resp_done))
        self.assertEqual(req_ids, {"0:1", "0:4"})
        viols, exited = load_mod.check_list_consistency(
            [{"job_id": "0:1", "state": "running"}, {"job_id": "0:4", "state": "running"}],
            list(req_ids),
        )
        self.assertEqual(viols, [])
        self.assertEqual(exited, 0)

    def test_workers_403_skipped_with_reason(self) -> None:
        state = _FakeApiState(api_key="tenant-key", workers_403=True)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "w403.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=2,
                viewers=1,
                duration=0.25,
                interval=0.02,
                detail_per_poll=1,
                seed=5,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="tenant-key")
            self.assertEqual(state.live_count(), 0)
            self.assertEqual(state.workers_hits, 1)
            records = _read_jsonl(out)
            skips = [r for r in records if r["type"] == "route_skip"]
            self.assertEqual(len(skips), 1)
            self.assertEqual(skips[0]["route"], "workers_list")
            self.assertEqual(skips[0]["status"], 403)
            self.assertEqual(skips[0]["reason"], "http_403_forbidden")
            list_reqs = [r for r in records if r.get("route") == "sandboxes_list"]
            self.assertGreaterEqual(len(list_reqs), 3)

    def test_slow_response_intended_latency_and_scheduled_window(self) -> None:
        # Gate poll 0 to push poll 1 well past its intended tick, then gate poll 1 until
        # strictly after the scheduled window end so it deterministically finishes in the drain tail.
        duration_s = 0.5
        interval_s = 0.03
        release_poll1 = threading.Event()
        release_poll2 = threading.Event()
        poll1_entered = threading.Event()
        poll2_entered = threading.Event()
        t_mark_holder: list[float] = []

        def _on_phase(phase: str) -> None:
            if phase == "before_measure":
                t_mark_holder.append(time.monotonic())

        def _on_list(hit_no: int) -> None:
            if hit_no == 1:
                poll1_entered.set()
                release_poll1.wait(timeout=5.0)
            elif hit_no == 2:
                poll2_entered.set()
                release_poll2.wait(timeout=5.0)

        state = _FakeApiState(api_key="k", on_list=_on_list)
        state.register_gate(release_poll1)
        state.register_gate(release_poll2)

        def _controller() -> None:
            if poll1_entered.wait(timeout=5.0):
                # Hold poll 0 past 3 intervals (>= 0.15s) while still leaving >= 0.6s in the window.
                time.sleep(3.0 * interval_s)
                release_poll1.set()
            if poll2_entered.wait(timeout=5.0):
                # Hold poll 1 until strictly after t_mark + duration_s + 0.05s >= t_end.
                target = (t_mark_holder[0] if t_mark_holder else time.monotonic()) + duration_s + 0.05
                rem = target - time.monotonic()
                if rem > 0.0:
                    time.sleep(rem)
                release_poll2.set()

        ctl = threading.Thread(target=_controller, name="test-slow-gate", daemon=True)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            ctl.start()
            out = Path(tmp) / "slow.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=2,
                viewers=1,
                duration=duration_s,
                interval=interval_s,
                detail_per_poll=0,
                seed=11,
            )
            complete = load_mod.run_load(cfg, api_url=srv.url, api_key="k", on_phase=_on_phase)
            ctl.join(timeout=5.0)
            self.assertEqual(state.live_count(), 0)
            self.assertEqual(_dashboard_threads(), [])
            # window_s is capped at the scheduled window, not inflated by poll 1's drain tail.
            self.assertAlmostEqual(complete["window_s"], duration_s, delta=0.02)
            lists = [r for r in _read_jsonl(out) if r.get("route") == "sandboxes_list"]
            lists.sort(key=lambda r: r["poll"])
            self.assertEqual(len(lists), 2)
            # Poll 1 waited behind poll 0's 3-interval hold past its intended_send_s.
            self.assertGreater(lists[1]["intended_latency_s"] - lists[1]["actual_latency_s"], interval_s)
            # Poll 1 started inside the window and finished strictly after measure_end_s.
            self.assertLess(lists[1]["actual_send_s"], complete["measure_end_s"])
            self.assertGreater(lists[1]["done_s"], complete["measure_end_s"])
            # Remaining ticks in [t_start, window_end) were dropped and counted.
            self.assertGreater(complete["dropped_polls"], 0)
            rendered = report_mod.format_report(report_mod.summarize_file(out))
            self.assertIn(f"\ndropped_polls: {complete['dropped_polls']}\n", f"\n{rendered}\n")

    def test_seeding_retries_503_transport_idempotency_and_exhaustion(self) -> None:
        with mock.patch.object(load_mod, "_SEED_RETRY_BASE_S", 0.005):
            # 1. Recoverable 503s and transport drop after server commit: retries reuse request_id
            #    so no duplicate sandbox is created.
            state1 = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit", "drop", "503", "503"],
            )
            with _FakeApiServer(state1) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "retry_ok.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=1,
                    history=1,
                    viewers=1,
                    duration=0.2,
                    interval=0.02,
                    detail_per_poll=0,
                    seed_concurrency=1,
                )
                comp = load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                self.assertEqual(state1.live_count(), 0)
                self.assertTrue(comp["cleanup_all_terminated"])
                self.assertEqual(comp["cleanup_in_doubt"], 0)
                self.assertEqual(comp["seed_retries"], 4)
                self.assertEqual(comp["seed_failures"], 0)
                self.assertEqual(comp["cleanup_created_total"], 2)
                self.assertEqual(len(state1.jobs), 2)
                # All 5 attempts for the first sandbox carried the exact same request_id and Idempotency-Key.
                self.assertEqual(len(set(state1.create_request_ids[:5])), 1)
                self.assertEqual(state1.create_request_ids[:5], state1.create_idempotency_keys[:5])
                rendered = report_mod.format_report(report_mod.summarize_file(out))
                self.assertIn("seeding: retries=4 failures=0", rendered)

            # 2. Exhausted 503 retries (>5 retries) fail the run, resolve the in-doubt id in cleanup,
            #    and leave zero live sandboxes.
            state2 = _FakeApiState(api_key="k", create_failures=["503"] * 6)
            with _FakeApiServer(state2) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "retry_fail.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=1,
                    viewers=1,
                    duration=0.1,
                    seed_concurrency=1,
                )
                with self.assertRaises(Exception) as ctx:
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                self.assertEqual(getattr(ctx.exception, "status", None), 503)
                self.assertEqual(state2.live_count(), 0)
                comp2 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                self.assertEqual(comp2["seed_retries"], 5)
                self.assertEqual(comp2["seed_failures"], 1)
                self.assertEqual(comp2["cleanup_in_doubt"], 0)
                self.assertTrue(comp2["cleanup_all_terminated"])

            # 3. Churn creates are measured events and are never retried during measurement;
            #    in-doubt churn creates are resolved only at cleanup.
            state3 = _FakeApiState(api_key="k")

            def _inject_churn_503(phase: str) -> None:
                if phase == "after_seed":
                    with state3.lock:
                        state3.create_failures.extend(["503", "503"])

            with _FakeApiServer(state3) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "churn_no_retry.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=2,
                    viewers=1,
                    duration=0.3,
                    interval=0.02,
                    event_rate=40.0,
                    churn_concurrency=1,
                )
                comp3 = load_mod.run_load(
                    cfg, api_url=srv.url, api_key="k", on_phase=_inject_churn_503
                )
                self.assertEqual(state3.live_count(), 0)
                self.assertEqual(comp3["seed_retries"], 0)
                self.assertGreaterEqual(comp3["churn_failed_events"], 2)
                self.assertEqual(comp3["cleanup_in_doubt"], 0)
                self.assertTrue(comp3["cleanup_all_terminated"])

    def test_in_doubt_creates_resolved_and_unreachable_cleanup(self) -> None:
        with mock.patch.object(load_mod, "_SEED_RETRY_BASE_S", 0.005):
            # 1. Seed create commits server-side and drops response, then every retry gets 503.
            #    Cleanup resolves the in-doubt request_id (same Idempotency-Key) and terminates it.
            state1 = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit", "503", "503", "503", "503", "503"],
            )
            with _FakeApiServer(state1) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "in_doubt_seed.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=1,
                    viewers=1,
                    duration=0.2,
                    interval=0.02,
                    seed_concurrency=1,
                )
                with self.assertRaises(Exception) as ctx:
                    load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                self.assertEqual(getattr(ctx.exception, "status", None), 503)
                self.assertEqual(state1.live_count(), 0)
                # Only 1 sandbox was ever committed on the server (idempotent resolution, no duplicate).
                self.assertEqual(len(state1.jobs), 1)
                # 6 seed attempts + 1 cleanup resolution attempt all reused the exact same request_id.
                self.assertEqual(len(state1.create_request_ids), 7)
                self.assertEqual(len(set(state1.create_request_ids)), 1)
                self.assertEqual(state1.create_request_ids, state1.create_idempotency_keys)
                comp1 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                self.assertEqual(comp1["cleanup_in_doubt"], 0)
                self.assertEqual(comp1["cleanup_remaining"], 0)
                self.assertTrue(comp1["cleanup_all_terminated"])

            # 2. Churn create commits server-side and drops response (plus 503 on the SDK's single
            #    reused-socket retry so the churn event fails): not retried by the harness during
            #    measurement, resolved and terminated during cleanup with the same request_id/Idempotency-Key.
            state2 = _FakeApiState(api_key="k")
            seed_creates_seen: list[int] = []

            def _after_seed_churn_drop(phase: str) -> None:
                if phase == "after_seed":
                    with state2.lock:
                        seed_creates_seen.append(len(state2.create_request_ids))
                        state2.create_failures.extend(["drop_after_commit", "503"])

            with _FakeApiServer(state2) as srv, tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / "in_doubt_churn.jsonl"
                cfg = load_mod.LoadConfig(
                    out=str(out),
                    resources=2,
                    viewers=1,
                    duration=0.25,
                    interval=0.02,
                    event_rate=20.0,
                    churn_concurrency=1,
                )
                comp2 = load_mod.run_load(
                    cfg, api_url=srv.url, api_key="k", on_phase=_after_seed_churn_drop
                )
                self.assertEqual(state2.live_count(), 0)
                self.assertEqual(comp2["cleanup_in_doubt"], 0)
                self.assertTrue(comp2["cleanup_all_terminated"])
                self.assertGreaterEqual(comp2["churn_failed_events"], 1)
                # Every create (seed, churn, cleanup) carried an explicit request_id matching Idempotency-Key.
                self.assertTrue(all(isinstance(r, str) and len(r) == 32 for r in state2.create_request_ids))
                self.assertEqual(state2.create_request_ids, state2.create_idempotency_keys)
                # The failed churn create's request_id appeared again at cleanup resolution.
                churn_and_cleanup_ids = state2.create_request_ids[seed_creates_seen[0] :]
                self.assertGreater(len(churn_and_cleanup_ids), len(set(churn_and_cleanup_ids)))

            # 3. Seed create cancelled during retry backoff after drop_after_commit:
            #    worker 0 commits+drops and enters backoff; worker 1 fails with 401 and sets stop_event.
            #    Cleanup resolves worker 0's in-doubt create and leaves zero live sandboxes.
            backoff_entered = threading.Event()

            def _on_create_backoff(_rid: str | None, fault: str | None) -> None:
                if fault == "drop_after_commit":
                    backoff_entered.set()
                elif fault == "401":
                    backoff_entered.wait(timeout=5.0)

            state3 = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit", "401"],
                on_create=_on_create_backoff,
            )
            state3.register_gate(backoff_entered)
            with mock.patch.object(load_mod, "_SEED_RETRY_BASE_S", 1.0):
                with _FakeApiServer(state3) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / "in_doubt_backoff.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=2,
                        viewers=0,
                        duration=0.2,
                        seed_concurrency=2,
                    )
                    with self.assertRaises(Exception) as ctx:
                        load_mod.run_load(cfg, api_url=srv.url, api_key="k")
                    self.assertEqual(getattr(ctx.exception, "status", None), 401)
                    self.assertTrue(backoff_entered.is_set())
                    self.assertEqual(state3.live_count(), 0)
                    self.assertEqual(len(state3.jobs), 1)
                    comp3 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                    self.assertEqual(comp3["cleanup_in_doubt"], 0)
                    self.assertTrue(comp3["cleanup_all_terminated"])

            # 4. Fake API becomes unreachable before cleanup resolves an in-doubt create:
            #    cleanup_in_doubt > 0, cleanup_all_terminated is False, and main() exits non-zero.
            stop_requested = threading.Event()
            listening_stopped = threading.Event()

            def _drop_and_stop(_rid: str | None, fault: str | None) -> None:
                if fault == "drop_after_commit":
                    stop_requested.set()
                    listening_stopped.wait(timeout=5.0)

            state4 = _FakeApiState(
                api_key="k",
                create_failures=["drop_after_commit"],
                on_create=_drop_and_stop,
            )
            state4.register_gate(listening_stopped)

            with _FakeApiServer(state4) as srv, tempfile.TemporaryDirectory() as tmp:
                def _stopper() -> None:
                    if stop_requested.wait(timeout=5.0):
                        srv.stop_accepting()
                        listening_stopped.set()

                stopper_t = threading.Thread(target=_stopper, name="test-srv-stopper", daemon=True)
                stopper_t.start()
                out = Path(tmp) / "in_doubt_unreachable.jsonl"
                env = {
                    "RVISOR_API_URL": srv.url,
                    "RVISOR_API_KEY": "k",
                    "RVISOR_API_KEY_FILE": None,
                    "RVISOR_RPC_URL": None,
                }
                try:
                    with _with_env(env):
                        rc = load_mod.main(
                            [
                                "--out",
                                str(out),
                                "--resources",
                                "0",
                                "--viewers",
                                "0",
                                "--duration",
                                "0.4",
                                "--interval",
                                "0.02",
                                "--event-rate",
                                "20",
                                "--churn-concurrency",
                                "1",
                            ]
                        )
                finally:
                    stop_requested.set()
                    stopper_t.join(timeout=5.0)
                self.assertNotEqual(rc, 0)
                comp4 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                self.assertGreater(comp4["cleanup_in_doubt"], 0)
                self.assertFalse(comp4["cleanup_all_terminated"])
                self.assertGreater(comp4["cleanup_errors"], 0)
                self.assertEqual(_dashboard_threads(), [])

    def test_churn_401_counts_in_auth_errors(self) -> None:
        for op_kind in ("create", "terminate"):
            with self.subTest(op=op_kind):
                state = _FakeApiState(api_key="k")
                # Inject 401 once churn begins (after seeding succeeds).
                orig_run = load_mod.run_load

                def _run_with_phase(cfg: load_mod.LoadConfig, **kwargs: Any) -> dict[str, Any]:
                    def _inject(phase: str) -> None:
                        if phase == "after_seed":
                            with state.lock:
                                if op_kind == "create":
                                    state.create_failures.append("401")
                                else:
                                    state.terminate_failures.append("401")

                    return orig_run(cfg, on_phase=_inject, **kwargs)

                with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / f"churn_401_{op_kind}.jsonl"
                    env = {
                        "RVISOR_API_URL": srv.url,
                        "RVISOR_API_KEY": "k",
                        "RVISOR_API_KEY_FILE": None,
                        "RVISOR_RPC_URL": None,
                    }
                    with _with_env(env), mock.patch.object(load_mod, "run_load", side_effect=_run_with_phase):
                        rc = load_mod.main(
                            [
                                "--out",
                                str(out),
                                "--resources",
                                "2",
                                "--viewers",
                                "0",
                                "--duration",
                                "0.3",
                                "--interval",
                                "0.02",
                                "--event-rate",
                                "30",
                                "--churn-concurrency",
                                "1",
                            ]
                        )
                    self.assertEqual(rc, 1)
                    self.assertEqual(state.live_count(), 0)
                    comp = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
                    self.assertGreaterEqual(comp["auth_errors"], 1)
                    self.assertEqual(comp["cleanup_in_doubt"], 0)
                    self.assertTrue(comp["cleanup_all_terminated"])

    def test_sigterm_and_sigint_subprocesses_and_signal_restoration(self) -> None:
        sdk_src = str(Path(__file__).resolve().parents[3] / "python" / "src")

        def _spawn_load(url: str, key: str, out: Path) -> subprocess.Popen[str]:
            env = dict(os.environ)
            env["PYTHONDONTWRITEBYTECODE"] = "1"
            env["PYTHONPATH"] = sdk_src
            env["RVISOR_API_URL"] = url
            env["RVISOR_API_KEY"] = key
            env.pop("RVISOR_API_KEY_FILE", None)
            env.pop("RVISOR_RPC_URL", None)
            return subprocess.Popen(
                [
                    sys.executable,
                    str(_THIS_DIR / "load.py"),
                    "--out",
                    str(out),
                    "--resources",
                    "4",
                    "--viewers",
                    "1",
                    "--duration",
                    "30",
                    "--interval",
                    "0.05",
                    "--detail-per-poll",
                    "1",
                ],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )

        # 1. SIGTERM with gated cleanup + second SIGTERM and SIGINT during cleanup:
        #    second signals must NOT abort cleanup; process exits 143 with interrupted=True, signal=SIGTERM.
        in_cleanup = threading.Event()
        allow_cleanup = threading.Event()

        def _gate_first_term(_jid: str) -> None:
            if not in_cleanup.is_set():
                in_cleanup.set()
                allow_cleanup.wait(timeout=10.0)

        state1 = _FakeApiState(api_key="sigterm-key", on_terminate=_gate_first_term)
        state1.register_gate(allow_cleanup)
        with _FakeApiServer(state1) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "sigterm.jsonl"
            proc = _spawn_load(srv.url, "sigterm-key", out)
            try:
                deadline = time.monotonic() + 10.0
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        break
                    with state1.lock:
                        ready = state1.list_hits >= 1 and len(state1.jobs) >= 4
                    if ready:
                        break
                    time.sleep(0.01)
                if proc.poll() is not None:
                    out_s, err_s = proc.communicate(timeout=5.0)
                    self.fail(
                        f"subprocess exited early ({proc.returncode}): stdout={out_s!r} stderr={err_s!r}"
                    )
                proc.send_signal(signal.SIGTERM)
                self.assertTrue(in_cleanup.wait(timeout=10.0), "subprocess did not enter cleanup")
                # Send a second SIGTERM and a SIGINT while cleanup is actively blocked on the gate.
                proc.send_signal(signal.SIGTERM)
                proc.send_signal(signal.SIGINT)
                time.sleep(0.05)
                self.assertIsNone(proc.poll(), "second signal aborted cleanup prematurely")
                allow_cleanup.set()
                stdout, stderr = proc.communicate(timeout=10.0)
            finally:
                allow_cleanup.set()
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5.0)

            self.assertEqual(proc.returncode, 143, f"stdout={stdout!r} stderr={stderr!r}")
            self.assertEqual(state1.live_count(), 0)
            comp1 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp1["interrupted"])
            self.assertEqual(comp1["signal"], "SIGTERM")
            self.assertTrue(comp1["cleanup_all_terminated"])
            self.assertEqual(comp1["cleanup_remaining"], 0)
            self.assertEqual(comp1["cleanup_in_doubt"], 0)
            self.assertEqual(comp1["cleanup_created_total"], 4)
            self.assertLess(comp1["window_s"], 25.0)

        # 2. SIGINT subprocess exits 130 with interrupted=True, signal=SIGINT after cleanup.
        state2 = _FakeApiState(api_key="sigint-key")
        with _FakeApiServer(state2) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "sigint.jsonl"
            proc = _spawn_load(srv.url, "sigint-key", out)
            try:
                deadline = time.monotonic() + 10.0
                while time.monotonic() < deadline:
                    if proc.poll() is not None:
                        break
                    with state2.lock:
                        ready = state2.list_hits >= 1 and len(state2.jobs) >= 4
                    if ready:
                        break
                    time.sleep(0.01)
                if proc.poll() is not None:
                    out_s, err_s = proc.communicate(timeout=5.0)
                    self.fail(
                        f"subprocess exited early ({proc.returncode}): stdout={out_s!r} stderr={err_s!r}"
                    )
                proc.send_signal(signal.SIGINT)
                stdout, stderr = proc.communicate(timeout=10.0)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5.0)

            self.assertEqual(proc.returncode, 130, f"stdout={stdout!r} stderr={stderr!r}")
            self.assertEqual(state2.live_count(), 0)
            comp2 = [r for r in _read_jsonl(out) if r["type"] == "complete"][0]
            self.assertTrue(comp2["interrupted"])
            self.assertEqual(comp2["signal"], "SIGINT")
            self.assertTrue(comp2["cleanup_all_terminated"])
            self.assertEqual(comp2["cleanup_remaining"], 0)
            self.assertEqual(comp2["cleanup_in_doubt"], 0)

        # 3. Signal handlers are restored in finally even if writer.write or writer.close raises.
        for fail_method in ("write", "close"):
            with self.subTest(writer_fail=fail_method):
                state3 = _FakeApiState(api_key="k")
                orig_sigint = signal.getsignal(signal.SIGINT)
                orig_sigterm = signal.getsignal(signal.SIGTERM)
                with _FakeApiServer(state3) as srv, tempfile.TemporaryDirectory() as tmp:
                    out = Path(tmp) / f"writer_fail_{fail_method}.jsonl"
                    cfg = load_mod.LoadConfig(
                        out=str(out),
                        resources=2,
                        viewers=1,
                        duration=0.1,
                        interval=0.05,
                        detail_per_poll=0,
                    )
                    orig_write = load_mod._JsonlWriter.write
                    orig_close = load_mod._JsonlWriter.close

                    def _boom_write(self_w: Any, rec: Any) -> None:
                        if rec.get("type") == "complete":
                            raise OSError("injected write failure")
                        orig_write(self_w, rec)

                    def _boom_close(self_w: Any) -> None:
                        orig_close(self_w)
                        raise OSError("injected close failure")

                    patch_target = (
                        mock.patch.object(load_mod._JsonlWriter, "write", _boom_write)
                        if fail_method == "write"
                        else mock.patch.object(load_mod._JsonlWriter, "close", _boom_close)
                    )
                    with patch_target:
                        with self.assertRaisesRegex(OSError, f"injected {fail_method} failure"):
                            load_mod.run_load(
                                cfg,
                                api_url=srv.url,
                                api_key="k",
                                install_signal_handlers=True,
                            )
                    self.assertEqual(state3.live_count(), 0)
                    self.assertEqual(signal.getsignal(signal.SIGINT), orig_sigint)
                    self.assertEqual(signal.getsignal(signal.SIGTERM), orig_sigterm)
                    self.assertEqual(_dashboard_threads(), [])

    def test_report_splits_the_median_at_the_middle_of_the_window(self) -> None:
        def request(route: str, send_s: float, latency_s: float) -> dict[str, Any]:
            return {"type": "request", "route": route, "viewer": 0, "status": 200, "error": None, "bytes": 10,
                    "actual_send_s": send_s, "done_s": send_s + latency_s, "actual_latency_s": latency_s}

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "cell.jsonl"
            records = [{"type": "meta", "args": {"viewers": 1}}]
            records += [request("sandboxes_list", 100.0 + i, 0.010) for i in range(5)]
            records += [request("sandboxes_list", 105.0 + i, 0.200) for i in range(5)]  # 105.0 is the middle
            records += [request("sandbox_detail", 101.0, 0.001)]
            records += [{"type": "complete", "measure_start_s": 100.0, "window_s": 10.0}]
            out.write_text("".join(json.dumps(r) + "\n" for r in records), encoding="utf-8")
            summary = report_mod.summarize_file(out)
            self.assertEqual(summary.half_p50_ms["sandboxes_list"], (10.0, 200.0))
            self.assertEqual(summary.half_p50_ms["sandbox_detail"], (1.0, None))
            self.assertIn("act_p50 ms by half of the window (first / second): "
                          "sandboxes_list=10.00 / 200.00, sandbox_detail=1.00 / -",
                          report_mod.format_report(summary))
            out.write_text("".join(json.dumps(r) + "\n" for r in records[:-1]), encoding="utf-8")
            self.assertNotIn("by half", report_mod.format_report(report_mod.summarize_file(out)))

    def test_report_nearest_rank_multi_file_and_duration_fallback(self) -> None:
        self.assertIsNone(report_mod.nearest_rank([], 50))
        self.assertEqual(report_mod.nearest_rank([42.0], 50), 42.0)
        self.assertEqual(report_mod.nearest_rank([42.0], 99), 42.0)

        vals = [float(i * 10) for i in range(1, 21)]
        self.assertEqual(report_mod.nearest_rank(vals, 50), 100.0)
        self.assertEqual(report_mod.nearest_rank(vals, 95), 190.0)
        self.assertEqual(report_mod.nearest_rank(vals, 99), 200.0)

        small = [float(i) for i in range(1, 11)]
        self.assertEqual(report_mod.nearest_rank(small, 50), 5.0)
        self.assertEqual(report_mod.nearest_rank(small, 95), 10.0)
        self.assertEqual(report_mod.nearest_rank(small, 99), 10.0)

        with tempfile.TemporaryDirectory() as tmp:
            p1 = Path(tmp) / "cell1.jsonl"
            p2 = Path(tmp) / "cell2.jsonl"
            recs1: list[dict[str, Any]] = [
                {
                    "type": "meta",
                    "args": {
                        "resources": 5,
                        "history": 2,
                        "viewers": 2,
                        "duration": 30.0,
                        "interval": 2.0,
                        "detail_per_poll": 0,
                        "event_rate": 10.0,
                        "burst_factor": 1.0,
                        "burst_seconds": 0.0,
                        "seed": 1,
                    },
                    "python_version": "3.12.0",
                    "platform": "Linux-6.0-x86_64",
                    "utc_start": "2026-01-01T00:00:00Z",
                }
            ]
            for i in range(1, 21):
                recs1.append(
                    {
                        "type": "request",
                        "viewer": i % 2,
                        "poll": i,
                        "route": "sandboxes_list",
                        "path": "/v1/frontend/sandboxes",
                        "intended_send_s": float(i),
                        "actual_send_s": float(i) + 0.001,
                        "done_s": float(i) + 0.001 + (i * 0.010),
                        "lateness_s": 0.001,
                        "actual_latency_s": i * 0.010,
                        "intended_latency_s": i * 0.020,
                        "status": 500 if i == 20 else 200,
                        "bytes": i * 100,
                        "error": "http_500" if i == 20 else None,
                        "checked": i != 20,
                    }
                )
            recs1.append(
                {
                    "type": "request",
                    "viewer": 0,
                    "poll": 1,
                    "route": "workers_list",
                    "path": "/v1/frontend/workers",
                    "actual_send_s": 1.02,
                    "done_s": 1.025,
                    "actual_latency_s": 0.005,
                    "poll_offset_s": 0.02,
                    "status": 200,
                    "bytes": 200,
                    "error": None,
                }
            )
            recs1.append({"type": "violation", "job_id": "0:1", "kind": "missing", "count": 0})
            recs1.append({"type": "violation", "job_id": "0:2", "kind": "duplicate", "count": 2})
            recs1.append(
                {
                    "type": "complete",
                    "window_s": 30.0,
                    "harness_cpu_s": 3.0,
                    "dropped_polls": 3,
                    "seed_retries": 2,
                    "seed_failures": 0,
                    "first_list_exited_entries": 2,
                    "churn_intended_events": 300,
                    "churn_intended_rate_per_s": 10.0,
                    "churn_succeeded_events": 285,
                    "churn_failed_events": 5,
                    "churn_achieved_rate_per_s": 9.5,
                    "cleanup_created_total": 150,
                    "cleanup_terminated_total": 150,
                    "cleanup_remaining": 0,
                    "cleanup_in_doubt": 0,
                    "cleanup_all_terminated": True,
                    "cleanup_errors": 0,
                }
            )
            # Second file: distinct data, NO complete record, requested duration=999.0 must be ignored
            # in favor of request span (max_done - min_send = 60.0s with 1 viewer -> 1.0 viewer-min).
            recs2: list[dict[str, Any]] = [
                {
                    "type": "meta",
                    "args": {
                        "resources": 1,
                        "history": 0,
                        "viewers": 1,
                        "duration": 999.0,
                        "interval": 1.0,
                        "detail_per_poll": 0,
                        "event_rate": 0.0,
                        "burst_factor": 1.0,
                        "burst_seconds": 0.0,
                        "seed": 2,
                    },
                },
                {
                    "type": "request",
                    "viewer": 0,
                    "poll": 0,
                    "route": "sandboxes_list",
                    "path": "/v1/frontend/sandboxes",
                    "intended_send_s": 100.0,
                    "actual_send_s": 100.0,
                    "done_s": 100.05,
                    "lateness_s": 0.0,
                    "actual_latency_s": 0.05,
                    "intended_latency_s": 0.05,
                    "status": 200,
                    "bytes": 500,
                    "error": None,
                    "checked": True,
                },
                {
                    "type": "request",
                    "viewer": 0,
                    "poll": 1,
                    "route": "sandboxes_list",
                    "path": "/v1/frontend/sandboxes",
                    "intended_send_s": 159.9,
                    "actual_send_s": 159.9,
                    "done_s": 160.0,
                    "lateness_s": 0.0,
                    "actual_latency_s": 0.1,
                    "intended_latency_s": 0.1,
                    "status": 200,
                    "bytes": 700,
                    "error": None,
                    "checked": True,
                },
            ]
            for path, recs in ((p1, recs1), (p2, recs2)):
                with open(path, "w", encoding="utf-8") as fh:
                    for r in recs:
                        fh.write(json.dumps(r) + "\n")

            s1 = report_mod.summarize_file(p1)
            self.assertEqual(len(s1.routes), 2)
            rs = s1.routes[0]
            self.assertEqual(rs.n, 20)
            self.assertEqual(rs.errors, 1)
            self.assertAlmostEqual(rs.actual_p50_ms or 0.0, 100.0, places=6)
            self.assertAlmostEqual(rs.actual_p95_ms or 0.0, 190.0, places=6)
            self.assertAlmostEqual(rs.actual_p99_ms or 0.0, 200.0, places=6)
            self.assertAlmostEqual(rs.intended_p50_ms or 0.0, 200.0, places=6)
            self.assertAlmostEqual(rs.intended_p99_ms or 0.0, 400.0, places=6)
            self.assertAlmostEqual(rs.req_per_viewer_min, 20.0, places=6)
            self.assertAlmostEqual(rs.mean_bytes, 1050.0, places=6)
            self.assertEqual(rs.max_bytes, 2000)
            self.assertAlmostEqual(rs.bytes_per_viewer_min, 21000.0, places=6)
            self.assertEqual(s1.list_reads_checked, 19)
            self.assertEqual(s1.violations_by_kind, {"missing": 1, "duplicate": 1})
            self.assertEqual(s1.exited_entries_first_list, 2)
            ws = s1.routes[1]
            self.assertIsNone(ws.intended_p50_ms)
            self.assertIsNone(ws.intended_max_ms)

            s2 = report_mod.summarize_file(p2)
            # Duration derived from 160.0 - 100.0 = 60.0s (1.0 viewer-min), NOT 999.0s.
            self.assertAlmostEqual(s2.routes[0].req_per_viewer_min, 2.0, places=6)
            self.assertAlmostEqual(s2.routes[0].bytes_per_viewer_min, 1200.0, places=6)

            buf = io.StringIO()
            old_stdout = sys.stdout
            try:
                sys.stdout = buf
                rc = report_mod.main([str(p1), str(p2)])
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc, 0)
            out_text = buf.getvalue()
            self.assertIn(f"=== {p1} ===", out_text)
            self.assertIn(f"=== {p2} ===", out_text)
            self.assertIn("harness: cpu 3.00 core-s over 30.00 s (10.0% of one core)", out_text)
            self.assertIn("dropped_polls: 3", out_text)
            self.assertIn("dropped_polls: -", out_text)
            self.assertIn("seeding: retries=2 failures=0", out_text)
            self.assertIn("cleanup: ok (terminated=150/150, remaining=0, in_doubt=0, errors=0)", out_text)
            self.assertIn("cleanup: missing completion record", out_text)

    def test_cli_env_key_file_and_burst_schedule(self) -> None:
        sched, avg_rate = load_mod.compute_churn_schedule(
            t_start=100.0,
            duration=2.0,
            event_rate=10.0,
            burst_factor=5.0,
            burst_seconds=0.5,
        )
        self.assertEqual(len(sched), 40)
        self.assertAlmostEqual(avg_rate, 20.0, places=6)
        in_burst = [t for t, b in sched if b]
        self.assertEqual(len(in_burst), 25)
        self.assertTrue(all(101.0 <= t < 101.5 for t in in_burst))

        state = _FakeApiState(api_key="env-file-key")
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            key_file = Path(tmp) / "api.key"
            key_file.write_text("env-file-key\n", encoding="utf-8")
            out = Path(tmp) / "cli.jsonl"
            env = {
                "RVISOR_API_URL": srv.url,
                "RVISOR_API_KEY": None,
                "RVISOR_RPC_URL": None,
                "RVISOR_API_KEY_FILE": str(key_file),
            }
            with _with_env(env):
                rc = load_mod.main(
                    [
                        "--out",
                        str(out),
                        "--resources",
                        "3",
                        "--viewers",
                        "1",
                        "--duration",
                        "0.25",
                        "--interval",
                        "0.02",
                        "--detail-per-poll",
                        "1",
                        "--seed",
                        "12",
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(state.live_count(), 0)
            rendered = report_mod.format_report(report_mod.summarize_file(out))
            self.assertIn("sandboxes_list", rendered)
            self.assertIn("workers_list", rendered)
            self.assertIn("sandbox_detail", rendered)
            self.assertIn("cleanup: ok", rendered)


if __name__ == "__main__":
    unittest.main()
