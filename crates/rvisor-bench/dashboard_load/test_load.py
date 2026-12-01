"""Unit and in-process fake-API tests for dashboard_load (load.py and report.py)."""

from __future__ import annotations

import http.client
import http.server
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
from typing import Any
import unittest
import urllib.parse

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

import load as load_mod
import report as report_mod


class _FakeApiState:
    def __init__(
        self,
        *,
        api_key: str = "test-bearer-key",
        inject_duplicate_id: bool = False,
        inject_drop_live_id: bool = False,
        workers_403: bool = False,
        slow_list_delay_s: float = 0.0,
        create_delay_s: float = 0.0,
        terminate_delay_s: float = 0.0,
    ) -> None:
        self.api_key = api_key
        self.inject_duplicate_id = inject_duplicate_id
        self.inject_drop_live_id = inject_drop_live_id
        self.workers_403 = workers_403
        self.slow_list_delay_s = slow_list_delay_s
        self.create_delay_s = create_delay_s
        self.terminate_delay_s = terminate_delay_s

        self.lock = threading.Lock()
        self.next_seq = 1
        self.jobs: dict[str, dict[str, Any]] = {}
        self.request_id_map: dict[str, str] = {}
        self.sent_wire_bytes: dict[str, list[int]] = {}
        self.workers_hits = 0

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

        def _send_json(self, status: int, reason: str, payload: dict[str, Any], *, record_path: str | None = None) -> None:
            body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
            conn_hdr = "close" if self.close_connection else "keep-alive"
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

        def _check_auth(self) -> bool:
            auth = self.headers.get("Authorization")
            if auth != f"Bearer {state.api_key}":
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
            if not raw.strip():
                return {}
            return json.loads(raw.decode("utf-8"))

        def do_POST(self) -> None:
            if not self._check_auth():
                return
            path = urllib.parse.urlsplit(self.path).path
            if path == "/v1/sandboxes":
                body = self._read_json_body()
                req_id = body.get("request_id")
                if state.create_delay_s > 0.0:
                    time.sleep(state.create_delay_s / 2.0)
                with state.lock:
                    if isinstance(req_id, str) and req_id in state.request_id_map:
                        jid = state.request_id_map[req_id]
                        job = dict(state.jobs[jid])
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
                if state.create_delay_s > 0.0:
                    time.sleep(state.create_delay_s / 2.0)
                self._send_json(201, "Created", job)
                return

            if path.startswith("/v1/sandboxes/") and path.endswith("/terminate"):
                _ = self._read_json_body()
                jid = path[len("/v1/sandboxes/") : -len("/terminate")]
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
                if state.slow_list_delay_s > 0.0:
                    time.sleep(state.slow_list_delay_s)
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
                    job = state.jobs.get(jid)
                    snap = dict(job) if job is not None else None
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
                    active = sum(1 for j in state.jobs.values() if j["state"] != "exited")
                if state.workers_403:
                    self._send_json(
                        403,
                        "Forbidden",
                        {
                            "error": "forbidden",
                            "message": "tenant API keys cannot list cluster workers",
                        },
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
                    "summary": {
                        "total": 1,
                        "ready": 1,
                        "draining": 0,
                        "reclaimable": 0,
                    },
                }
                self._send_json(200, "OK", payload, record_path=path)
                return

            if path == "/v1/frontend/quotas":
                with state.lock:
                    active = sum(1 for j in state.jobs.values() if j["state"] != "exited")
                tier_cfg = {
                    "max_concurrent_jobs": 1000,
                    "max_create_rate_per_sec": 1000,
                    "burst": 1000,
                    "max_memory_mib": 1048576,
                }
                tier_usage = {
                    "configured": tier_cfg,
                    "per_shard_max_concurrent_jobs": 1000,
                    "per_shard_max_memory_mib": 1048576,
                    "active_jobs": active,
                    "active_memory_mib": active * 256,
                    "per_shard": {"0": {"active_jobs": active, "active_memory_mib": active * 256}},
                }
                payload = {
                    "surface": "frontend_readonly_v1",
                    "quotas": [
                        {
                            "tenant_id": 1,
                            "name": "default",
                            "quota_mode": "home_shard",
                            "enabled": True,
                            "shard_count": 1,
                            "on_demand": tier_usage,
                            "spot": tier_usage,
                            "batch": tier_usage,
                        }
                    ],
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
        self.port = self._srv.server_port
        self.url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._srv.serve_forever, daemon=True)

    def __enter__(self) -> _FakeApiServer:
        self._thread.start()
        return self

    def __exit__(self, *_exc: Any) -> None:
        self._srv.shutdown()
        self._srv.server_close()
        self._thread.join(timeout=5.0)


def _read_jsonl(path: Path) -> list[dict[str, Any]]:
    with open(path, "r", encoding="utf-8") as fh:
        return [json.loads(line) for line in fh if line.strip()]


class DashboardLoadTests(unittest.TestCase):
    def test_bearer_auth_enforced_and_quotas_route_shape(self) -> None:
        state = _FakeApiState(api_key="secret-123")
        with _FakeApiServer(state) as srv:
            conn = http.client.HTTPConnection("127.0.0.1", srv.port, timeout=5.0)
            try:
                conn.request("GET", "/v1/frontend/sandboxes")
                resp = conn.getresponse()
                resp.read()
                self.assertEqual(resp.status, 401)

                conn.request(
                    "GET",
                    "/v1/frontend/quotas",
                    headers={"Authorization": "Bearer secret-123"},
                )
                resp2 = conn.getresponse()
                body = json.loads(resp2.read().decode("utf-8"))
                self.assertEqual(resp2.status, 200)
                self.assertEqual(body["surface"], "frontend_readonly_v1")
                self.assertEqual(len(body["quotas"]), 1)
            finally:
                conn.close()

    def test_seed_history_cleanup_and_exact_wire_bytes(self) -> None:
        state = _FakeApiState(api_key="key-ok")
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "run.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=6,
                history=4,
                viewers=2,
                duration=0.35,
                interval=0.1,
                detail_per_poll=2,
                event_rate=0.0,
                seed=42,
            )
            complete = load_mod.run_load(cfg, api_url=srv.url, api_key="key-ok")

            self.assertEqual(state.live_count(), 0)
            self.assertTrue(complete["cleanup_all_terminated"])
            self.assertEqual(complete["seeded_count"], 6)
            self.assertEqual(complete["history_created"], 4)
            self.assertEqual(complete["history_terminated"], 4)
            self.assertEqual(complete["first_list_exited_entries"], 4)
            self.assertEqual(complete["cleanup_created_total"], 10)
            self.assertEqual(complete["cleanup_terminated_total"], 10)

            records = _read_jsonl(out)
            meta = [r for r in records if r["type"] == "meta"][0]
            self.assertNotIn("api_key", json.dumps(meta))
            self.assertTrue(meta["utc_start"].endswith("Z"))

            violations = [r for r in records if r["type"] == "violation"]
            self.assertEqual(violations, [])

            reqs = [r for r in records if r["type"] == "request"]
            self.assertGreater(len(reqs), 0)
            recorded_by_path: dict[str, list[int]] = {}
            for r in reqs:
                recorded_by_path.setdefault(r["path"], []).append(r["bytes"])
            for path, sent_list in state.sent_wire_bytes.items():
                self.assertEqual(sorted(recorded_by_path.get(path, [])), sorted(sent_list))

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
            records = _read_jsonl(out)
            comp = [r for r in records if r["type"] == "complete"][0]
            self.assertTrue(comp["cleanup_all_terminated"])
            self.assertEqual(comp["cleanup_created_total"], 10)
            self.assertEqual(comp["cleanup_terminated_total"], 10)
            self.assertIn("injected midway failure", comp["error"])

    def test_duplicate_injection_detected(self) -> None:
        state = _FakeApiState(api_key="k", inject_duplicate_id=True)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "dup.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=4,
                viewers=1,
                duration=0.25,
                interval=0.1,
                detail_per_poll=0,
                seed=3,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            records = _read_jsonl(out)
            violations = [r for r in records if r["type"] == "violation"]
            self.assertGreater(len(violations), 0)
            self.assertTrue(all(v["kind"] == "duplicate" for v in violations))
            self.assertTrue(all(v["count"] == 2 for v in violations))
            for v in violations:
                self.assertIn("job_id", v)
                self.assertIn("actual_send_s", v)
                self.assertIn("done_s", v)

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
                interval=0.1,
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
            self.assertIn("harness: list send lateness ms p50=", text)

    def test_missing_live_id_injection_detected(self) -> None:
        state = _FakeApiState(api_key="k", inject_drop_live_id=True)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "miss.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=4,
                viewers=1,
                duration=0.25,
                interval=0.1,
                detail_per_poll=0,
                seed=4,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            records = _read_jsonl(out)
            violations = [r for r in records if r["type"] == "violation"]
            self.assertGreater(len(violations), 0)
            self.assertTrue(all(v["kind"] == "missing" for v in violations))

    def test_in_flux_ids_not_reported_under_churn(self) -> None:
        # Both create and terminate overlap list reads while in-flight.
        state = _FakeApiState(api_key="k", create_delay_s=0.06, terminate_delay_s=0.06)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "flux.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=6,
                viewers=2,
                duration=0.6,
                interval=0.04,
                detail_per_poll=1,
                event_rate=15.0,
                burst_factor=2.0,
                burst_seconds=0.2,
                seed=9,
            )
            complete = load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            self.assertTrue(complete["cleanup_all_terminated"])
            self.assertGreater(complete["churn_succeeded_events"], 0)
            records = _read_jsonl(out)
            violations = [r for r in records if r["type"] == "violation"]
            self.assertEqual(violations, [])

        # Direct boundary unit check on LifecycleTracker + check_list_consistency.
        tracker = load_mod.LifecycleTracker()
        t_create_before = tracker.record_created_live("0:1")
        req_send = t_create_before + 0.01
        t_term_during = req_send + 0.01
        resp_done = req_send + 0.02
        t_create_during = req_send + 0.005
        tracker._active_windows["0:2"] = [t_create_during, None]  # create in flux
        tracker._active_windows["0:3"] = [t_create_before, t_term_during]  # term in flux
        tracker._active_windows["0:4"] = [t_create_before, resp_done + 0.01]  # must appear
        req_ids = set(tracker.required_live_ids(req_send, resp_done))
        self.assertEqual(req_ids, {"0:1", "0:4"})
        # Returning only 0:1 and 0:4 (omitting in-flux 0:2 and 0:3) yields zero violations.
        sandboxes = [
            {"job_id": "0:1", "state": "running"},
            {"job_id": "0:4", "state": "running"},
        ]
        viols, exited = load_mod.check_list_consistency(sandboxes, list(req_ids))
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
                duration=0.35,
                interval=0.06,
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
            list_reqs = [
                r for r in records if r["type"] == "request" and r["route"] == "sandboxes_list"
            ]
            self.assertGreaterEqual(len(list_reqs), 3)

    def test_slow_response_shows_intended_greater_than_actual_latency(self) -> None:
        # Interval is 0.05s while list response takes 0.14s -> viewer falls behind open-loop schedule.
        state = _FakeApiState(api_key="k", slow_list_delay_s=0.14)
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "slow.jsonl"
            cfg = load_mod.LoadConfig(
                out=str(out),
                resources=2,
                viewers=1,
                duration=0.45,
                interval=0.05,
                detail_per_poll=0,
                seed=11,
            )
            load_mod.run_load(cfg, api_url=srv.url, api_key="k")
            self.assertEqual(state.live_count(), 0)
            records = _read_jsonl(out)
            list_reqs = [
                r for r in records if r["type"] == "request" and r["route"] == "sandboxes_list"
            ]
            self.assertGreaterEqual(len(list_reqs), 2)
            # Second poll (poll >= 1) started late so intended_latency_s > actual_latency_s.
            later = [r for r in list_reqs if r["poll"] >= 1]
            self.assertGreater(len(later), 0)
            self.assertTrue(
                any(r["intended_latency_s"] - r["actual_latency_s"] > 0.05 for r in later),
                f"expected intended latency to exceed actual latency; got {later}",
            )

    def test_report_nearest_rank_and_formatting_hand_computed(self) -> None:
        # 20 sorted values: 10, 20, ..., 200 ms.
        # Nearest-rank: p50 -> rank 10 (100.0), p95 -> rank 19 (190.0), p99 -> rank 20 (200.0).
        vals = [float(i * 10) for i in range(1, 21)]
        self.assertEqual(report_mod.nearest_rank(vals, 50), 100.0)
        self.assertEqual(report_mod.nearest_rank(vals, 95), 190.0)
        self.assertEqual(report_mod.nearest_rank(vals, 99), 200.0)

        # 10 sorted values: 1..10 -> p50=5, p95=10, p99=10.
        small = [float(i) for i in range(1, 11)]
        self.assertEqual(report_mod.nearest_rank(small, 50), 5.0)
        self.assertEqual(report_mod.nearest_rank(small, 95), 10.0)
        self.assertEqual(report_mod.nearest_rank(small, 99), 10.0)

        # Verify report.py end-to-end on a fixed JSONL sample with hand-computed outputs.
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
                    "seed": 1,
                    "python_version": "3.12.0",
                    "platform": "Linux-6.0-x86_64",
                    "utc_start": "2026-01-01T00:00:00Z",
                }
            ]
            # 20 samples: actual latencies 10..200 ms, intended latencies 20..400 ms, bytes 100..2000.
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
                    }
                )
            recs1.append({"type": "violation", "job_id": "0:1", "kind": "missing", "count": 0})
            recs1.append({"type": "violation", "job_id": "0:2", "kind": "duplicate", "count": 2})
            recs1.append(
                {
                    "type": "complete",
                    "duration_actual_s": 30.0,
                    "first_list_exited_entries": 2,
                    "churn_intended_events": 300,
                    "churn_intended_rate_per_s": 10.0,
                    "churn_succeeded_events": 285,
                    "churn_failed_events": 5,
                    "churn_achieved_rate_per_s": 9.5,
                    "cleanup_created_total": 150,
                    "cleanup_terminated_total": 150,
                    "cleanup_remaining": 0,
                    "cleanup_all_terminated": True,
                    "cleanup_errors": 0,
                }
            )
            with open(p1, "w", encoding="utf-8") as fh:
                for r in recs1:
                    fh.write(json.dumps(r) + "\n")
            with open(p2, "w", encoding="utf-8") as fh:
                for r in recs1:
                    fh.write(json.dumps(r) + "\n")

            summary = report_mod.summarize_file(p1)
            self.assertEqual(len(summary.routes), 1)
            rs = summary.routes[0]
            self.assertEqual(rs.n, 20)
            self.assertEqual(rs.errors, 1)
            self.assertAlmostEqual(rs.actual_p50_ms or 0.0, 100.0, places=6)
            self.assertAlmostEqual(rs.actual_p95_ms or 0.0, 190.0, places=6)
            self.assertAlmostEqual(rs.actual_p99_ms or 0.0, 200.0, places=6)
            self.assertAlmostEqual(rs.actual_max_ms or 0.0, 200.0, places=6)
            self.assertAlmostEqual(rs.intended_p50_ms or 0.0, 200.0, places=6)
            self.assertAlmostEqual(rs.intended_p95_ms or 0.0, 380.0, places=6)
            self.assertAlmostEqual(rs.intended_p99_ms or 0.0, 400.0, places=6)
            self.assertAlmostEqual(rs.intended_max_ms or 0.0, 400.0, places=6)
            # viewer_minutes = 2 * (30 / 60) = 1.0
            self.assertAlmostEqual(rs.req_per_viewer_min, 20.0, places=6)
            self.assertAlmostEqual(rs.mean_bytes, 1050.0, places=6)
            self.assertEqual(rs.max_bytes, 2000)
            self.assertAlmostEqual(rs.bytes_per_viewer_min, 21000.0, places=6)
            self.assertEqual(summary.violations_by_kind, {"missing": 1, "duplicate": 1})
            self.assertEqual(summary.exited_entries_first_list, 2)

            # Multi-file CLI prints one table per file, never averages across files.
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
            self.assertIn("missing=1", out_text)
            self.assertIn("duplicate=1", out_text)
            self.assertIn("cleanup: ok", out_text)

    def test_cli_env_key_file_and_burst_schedule(self) -> None:
        # Check midpoint burst schedule: R=10/s for 2.0s, burst 5x (50/s) for 0.5s at midpoint [1.0, 1.5].
        # Expected: 10*1.0 + 50*0.5 + 10*0.5 = 40 events, average intended rate = 20.0/s.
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

        # Run load.main() reading RVISOR_API_URL and RVISOR_API_KEY_FILE from environment.
        state = _FakeApiState(api_key="env-file-key")
        with _FakeApiServer(state) as srv, tempfile.TemporaryDirectory() as tmp:
            key_file = Path(tmp) / "api.key"
            key_file.write_text("env-file-key\n", encoding="utf-8")
            out = Path(tmp) / "cli.jsonl"
            env_keys = ("RVISOR_API_URL", "RVISOR_API_KEY", "RVISOR_API_KEY_FILE", "RVISOR_RPC_URL")
            saved = {k: os.environ.get(k) for k in env_keys}
            try:
                os.environ["RVISOR_API_URL"] = srv.url
                os.environ.pop("RVISOR_API_KEY", None)
                os.environ.pop("RVISOR_RPC_URL", None)
                os.environ["RVISOR_API_KEY_FILE"] = str(key_file)
                rc = load_mod.main(
                    [
                        "--out",
                        str(out),
                        "--resources",
                        "3",
                        "--viewers",
                        "1",
                        "--duration",
                        "0.2",
                        "--interval",
                        "0.08",
                        "--detail-per-poll",
                        "1",
                        "--seed",
                        "12",
                    ]
                )
            finally:
                for k, v in saved.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v
            self.assertEqual(rc, 0)
            self.assertEqual(state.live_count(), 0)
            summary = report_mod.summarize_file(out)
            rendered = report_mod.format_report(summary)
            self.assertIn("sandboxes_list", rendered)
            self.assertIn("workers_list", rendered)
            self.assertIn("sandbox_detail", rendered)
            self.assertIn("cleanup: ok", rendered)


if __name__ == "__main__":
    unittest.main()
