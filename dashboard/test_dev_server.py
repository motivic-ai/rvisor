"""Unit tests for `dashboard/dev_server.py` (stdlib unittest, port 0 only)."""

from __future__ import annotations

import http.client
import io
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import redirect_stderr
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

import dev_server


class FakeClock:
    def __init__(self, start: float = 100.0) -> None:
        self.now = start

    def __call__(self) -> float:
        return self.now

    def advance(self, seconds: float) -> None:
        self.now += seconds


class _ServerThread:
    def __init__(self, server: ThreadingHTTPServer) -> None:
        self.server = server
        self.thread = threading.Thread(
            target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True
        )

    def __enter__(self) -> ThreadingHTTPServer:
        self.thread.start()
        return self.server

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


def _request(
    port: int,
    method: str,
    path: str,
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
) -> tuple[int, dict[str, str], bytes]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request(method, path, body=body, headers=headers or {})
        resp = conn.getresponse()
        data = resp.read()
        resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        return resp.status, resp_headers, data
    finally:
        conn.close()


class SyntheticDatasetTests(unittest.TestCase):
    def test_synthetic_shapes_match_api(self) -> None:
        clock = FakeClock(1000.0)
        ds = dev_server.SyntheticDataset(200, churn_rate=0.0, seed=7, shard_count=4, clock=clock)

        # 1. /v1/frontend/sandboxes
        list_payload = json.loads(ds.render_sandboxes_json().decode("utf-8"))
        self.assertEqual(list_payload["surface"], "frontend_readonly_v1")
        self.assertEqual(set(list_payload.keys()), {"surface", "sandboxes", "summary"})

        summary = list_payload["summary"]
        self.assertEqual(
            set(summary.keys()),
            {"total", "pending", "placed", "running", "exited", "shard_count"},
        )
        self.assertEqual(summary["total"], 200)
        self.assertEqual(summary["shard_count"], 4)
        self.assertEqual(
            summary["pending"] + summary["placed"] + summary["running"] + summary["exited"],
            summary["total"],
        )

        allowed_item_keys = {
            "job_id",
            "state",
            "runtime",
            "tenant_id",
            "worker_id",
            "attempt",
            "epoch",
            "control_endpoint",
            "exit",
        }
        required_item_keys = {"job_id", "state", "runtime", "tenant_id"}
        allowed_states = {"pending", "placed", "running", "exited", "stopped"}

        for item in list_payload["sandboxes"]:
            keys = set(item.keys())
            self.assertTrue(required_item_keys.issubset(keys), f"missing keys in {keys}")
            self.assertTrue(keys.issubset(allowed_item_keys), f"unexpected keys in {keys}")
            self.assertIn(item["state"], allowed_states)
            self.assertIn(item["runtime"], {"rvisor", "bare"})
            if "exit" in item:
                self.assertEqual(
                    set(item["exit"].keys()),
                    {"reason", "exit_code", "exited_at_unix_ms", "exit_count"},
                )

        # 2. /v1/frontend/sandboxes/<id>
        sample_id = list_payload["sandboxes"][0]["job_id"]
        status, detail_raw = ds.render_sandbox_detail_json(sample_id)
        self.assertEqual(status, 200)
        detail = json.loads(detail_raw.decode("utf-8"))
        self.assertEqual(detail["surface"], "frontend_readonly_v1")
        self.assertEqual(detail["job_id"], sample_id)
        for req_key in ("state", "runtime", "tenant_id", "cpu_millis", "memory_mib", "tier"):
            self.assertIn(req_key, detail)

        bad_status, _ = ds.render_sandbox_detail_json("not-an-id")
        self.assertEqual(bad_status, 400)
        miss_status, _ = ds.render_sandbox_detail_json("0:9999999")
        self.assertEqual(miss_status, 404)

        # 3. /v1/frontend/workers
        workers_payload = json.loads(ds.render_workers_json().decode("utf-8"))
        self.assertEqual(workers_payload["surface"], "frontend_readonly_v1")
        self.assertEqual(set(workers_payload.keys()), {"surface", "workers", "summary"})
        self.assertEqual(
            set(workers_payload["summary"].keys()),
            {"total", "ready", "draining", "reclaimable"},
        )
        self.assertGreater(len(workers_payload["workers"]), 0)
        w0 = workers_payload["workers"][0]
        for req_key in (
            "worker_id",
            "state",
            "arch",
            "lease_term",
            "draining",
            "reclaimable",
            "region_id",
            "az_id",
            "vpc_id",
            "cpus",
            "mem_mb",
            "cpu_millis_total",
            "cpu_millis_available",
            "memory_mib_total",
            "memory_mib_available",
            "active_sandboxes",
        ):
            self.assertIn(req_key, w0)

        # 4. /v1/frontend/quotas
        q_status, quotas_raw = ds.render_quotas_json()
        self.assertEqual(q_status, 200)
        quotas_payload = json.loads(quotas_raw.decode("utf-8"))
        self.assertEqual(quotas_payload["surface"], "frontend_readonly_v1")
        self.assertEqual(set(quotas_payload.keys()), {"surface", "quotas"})
        self.assertGreater(len(quotas_payload["quotas"]), 0)
        q0 = quotas_payload["quotas"][0]
        for req_key in ("tenant_id", "name", "quota_mode", "enabled", "shard_count", "on_demand", "spot", "batch"):
            self.assertIn(req_key, q0)
        for tier in ("on_demand", "spot", "batch"):
            self.assertEqual(
                set(q0[tier].keys()),
                {
                    "configured",
                    "per_shard_max_concurrent_jobs",
                    "per_shard_max_memory_mib",
                    "active_jobs",
                    "active_memory_mib",
                    "per_shard",
                },
            )
            self.assertEqual(
                set(q0[tier]["configured"].keys()),
                {"max_concurrent_jobs", "max_create_rate_per_sec", "burst", "max_memory_mib"},
            )

    def test_churn_is_deterministic_with_injected_clock(self) -> None:
        clock_a = FakeClock(50.0)
        clock_b = FakeClock(50.0)
        ds_a = dev_server.SyntheticDataset(100, churn_rate=25.0, seed=42, clock=clock_a)
        ds_b = dev_server.SyntheticDataset(100, churn_rate=25.0, seed=42, clock=clock_b)

        snap_a0 = ds_a.render_sandboxes_json()
        snap_b0 = ds_b.render_sandboxes_json()
        self.assertEqual(snap_a0, snap_b0)

        # Advance both injected clocks identically.
        clock_a.advance(1.2)
        clock_b.advance(1.2)
        snap_a1 = ds_a.render_sandboxes_json()
        snap_b1 = ds_b.render_sandboxes_json()
        self.assertEqual(snap_a1, snap_b1)
        self.assertNotEqual(snap_a0, snap_a1)

        ids_0 = {s["job_id"] for s in json.loads(snap_a0)["sandboxes"]}
        ids_1 = {s["job_id"] for s in json.loads(snap_a1)["sandboxes"]}
        self.assertNotEqual(ids_0, ids_1)
        self.assertEqual(len(ids_1), 100)

    def test_synthetic_metrics_route_is_deterministic_and_covers_all_scenarios(self) -> None:
        clock = FakeClock(1000.0)
        ds = dev_server.SyntheticDataset(64, churn_rate=0.0, seed=7, shard_count=4, clock=clock)
        list_payload = json.loads(ds.render_sandboxes_json().decode("utf-8"))
        ids = [s["job_id"] for s in list_payload["sandboxes"]]

        t0 = "1764580800000"
        t1 = "1764584400000"
        expected_reasons = {
            "never_sampled",
            "expired",
            "runtime_has_no_cgroup",
            "worker_gone",
        }
        seen_reasons: set[str] = set()
        saw_normal = False
        saw_gap_and_reset = False

        for job_id in ids:
            status_a, raw_a = ds.render_sandbox_metrics_json(job_id, t0_param=t0, t1_param=t1)
            status_b, raw_b = ds.render_sandbox_metrics_json(job_id, t0_param=t0, t1_param=t1)
            self.assertEqual(status_a, 200)
            self.assertEqual(status_b, 200)
            self.assertEqual(raw_a, raw_b)

            payload = json.loads(raw_a.decode("utf-8"))
            self.assertEqual(
                set(payload.keys()),
                {"attempt", "interval_ms", "points", "requested", "no_samples"},
            )
            self.assertIsInstance(payload["attempt"], int)
            self.assertGreater(payload["interval_ms"], 0)
            self.assertEqual(set(payload["requested"].keys()), {"cpu_millis", "memory_mib"})
            self.assertLessEqual(len(payload["points"]), 720)

            reason = payload["no_samples"]
            if reason is not None:
                self.assertIn(reason, expected_reasons)
                self.assertEqual(payload["points"], [])
                seen_reasons.add(reason)
            else:
                pts = payload["points"]
                self.assertGreater(len(pts), 0)
                has_gap = False
                has_reset = False
                for i in range(1, len(pts)):
                    dt = pts[i]["t_unix_ms"] - pts[i - 1]["t_unix_ms"]
                    self.assertGreater(dt, 0)
                    if dt > 2 * payload["interval_ms"]:
                        has_gap = True
                    if pts[i]["cpu_usec_total"] < pts[i - 1]["cpu_usec_total"]:
                        has_reset = True
                if has_gap and has_reset:
                    saw_gap_and_reset = True
                elif not has_gap and not has_reset:
                    saw_normal = True

        self.assertEqual(seen_reasons, expected_reasons)
        self.assertTrue(saw_normal, "expected at least one smooth normal metrics series")
        self.assertTrue(saw_gap_and_reset, "expected at least one series with a gap and counter reset")

        # Attempt override and validation errors.
        status, raw = ds.render_sandbox_metrics_json(ids[0], t0_param=t0, t1_param=t1, attempt_param="4")
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(raw.decode("utf-8"))["attempt"], 4)

        # Boundary max time (2**53 - 1) is accepted; out-of-range times/attempts return 400.
        max_time = (1 << 53) - 1
        status, _ = ds.render_sandbox_metrics_json(
            ids[0], t0_param=str(max_time - 60_000), t1_param=str(max_time)
        )
        self.assertEqual(status, 200)

        self.assertEqual(ds.render_sandbox_metrics_json("bad-id")[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json("0:9999999")[0], 404)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], t0_param="abc")[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], t0_param=t1, t1_param=t0)[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], attempt_param="-1")[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], t1_param=str(10**400))[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], t0_param=str(1 << 53))[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], t0_param="-1")[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], t0_param=str(max_time))[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], attempt_param=str(1 << 32))[0], 400)
        self.assertEqual(ds.render_sandbox_metrics_json(ids[0], attempt_param=str(10**400))[0], 400)


class ProxyAndHttpServerTests(unittest.TestCase):
    def test_proxy_forwards_get_with_bearer_refuses_post_and_hides_key(self) -> None:
        secret_key = "test-secret-bearer-token-9999"
        received: list[tuple[str, str, str | None]] = []

        class FakeUpstreamHandler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                auth = self.headers.get("Authorization")
                received.append(("GET", self.path, auth))
                if self.path == "/v1/frontend/workers":
                    body = json.dumps(
                        {"error": "forbidden", "message": "tenant cannot list workers"}
                    ).encode("utf-8")
                    self.send_response(403)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if self.path == "/v1/frontend/echo-leak":
                    # Simulate a buggy upstream that tries to echo the bearer header.
                    body = json.dumps({"echo": auth}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                body = json.dumps(
                    {
                        "surface": "frontend_readonly_v1",
                        "sandboxes": [],
                        "summary": {
                            "total": 0,
                            "pending": 0,
                            "placed": 0,
                            "running": 0,
                            "exited": 0,
                            "shard_count": 1,
                        },
                    }
                ).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self) -> None:
                received.append(("POST", self.path, self.headers.get("Authorization")))
                self.send_response(200)
                self.end_headers()

        with tempfile.TemporaryDirectory() as tmpdir:
            key_path = Path(tmpdir) / "api.key"
            key_path.write_text(f"{secret_key}\n", encoding="utf-8")
            loaded_key = dev_server.load_api_key(env_key="", key_file=str(key_path))
            self.assertEqual(loaded_key, secret_key)

            upstream = ThreadingHTTPServer(("127.0.0.1", 0), FakeUpstreamHandler)
            upstream_port = upstream.server_address[1]

            with _ServerThread(upstream):
                proxy = dev_server.DashboardServer(
                    ("127.0.0.1", 0),
                    api_url=f"http://127.0.0.1:{upstream_port}",
                    api_key=loaded_key,
                    quiet=True,
                )
                proxy_port = proxy.server_address[1]
                with _ServerThread(proxy):
                    # GET forwarded with Authorization: Bearer <key>
                    status, headers, data = _request(proxy_port, "GET", "/v1/frontend/sandboxes")
                    self.assertEqual(status, 200)
                    self.assertIn("application/json", headers.get("content-type", ""))
                    self.assertNotIn(secret_key.encode("utf-8"), data)
                    self.assertEqual(
                        received[-1],
                        ("GET", "/v1/frontend/sandboxes", f"Bearer {secret_key}"),
                    )

                    # Metrics route with query string is forwarded with Bearer auth
                    status, headers, data = _request(
                        proxy_port,
                        "GET",
                        "/v1/frontend/sandboxes/0%3A1/metrics?t0=1000&t1=2000&attempt=1",
                    )
                    self.assertEqual(status, 200)
                    self.assertIn("application/json", headers.get("content-type", ""))
                    self.assertEqual(
                        received[-1],
                        (
                            "GET",
                            "/v1/frontend/sandboxes/0:1/metrics?t0=1000&t1=2000&attempt=1",
                            f"Bearer {secret_key}",
                        ),
                    )

                    # 403 from upstream passed through without leaking key
                    status, _, data = _request(proxy_port, "GET", "/v1/frontend/workers")
                    self.assertEqual(status, 403)
                    self.assertNotIn(secret_key.encode("utf-8"), data)

                    # Even if upstream tries to echo the key, proxy strips it from response
                    status, _, data = _request(proxy_port, "GET", "/v1/frontend/echo-leak")
                    self.assertEqual(status, 200)
                    self.assertNotIn(secret_key.encode("utf-8"), data)

                    # POST is refused with 405 and never forwarded upstream
                    before_count = len(received)
                    status, headers, data = _request(
                        proxy_port, "POST", "/v1/frontend/sandboxes", body=b"{}"
                    )
                    self.assertEqual(status, 405)
                    self.assertEqual(headers.get("allow"), "GET, HEAD")
                    self.assertEqual(len(received), before_count)
                    self.assertNotIn(secret_key.encode("utf-8"), data)

                    # DELETE is also refused with 405
                    status, _, _ = _request(proxy_port, "DELETE", "/v1/sandboxes/0:1")
                    self.assertEqual(status, 405)
                    self.assertEqual(len(received), before_count)

    def test_synthetic_http_endpoints_and_static_safety(self) -> None:
        clock = FakeClock(10.0)
        ds = dev_server.SyntheticDataset(25, churn_rate=0.0, seed=3, clock=clock)
        with tempfile.TemporaryDirectory() as tmpdir:
            dist_dir = Path(tmpdir) / "dist"
            assets_dir = dist_dir / "assets"
            assets_dir.mkdir(parents=True)
            (dist_dir / "index.html").write_text("<!doctype html><div id='root'></div>", encoding="utf-8")
            (assets_dir / "app.js").write_text("console.log('ok');", encoding="utf-8")
            # Place disallowed files inside dist to confirm they are still refused.
            (dist_dir / "dev_server.py").write_text("# py", encoding="utf-8")
            (dist_dir / "package-lock.json").write_text("{}", encoding="utf-8")
            (dist_dir / ".npmrc").write_text("registry=https://registry.npmjs.org/\n", encoding="utf-8")
            (dist_dir / "App.tsx").write_text("export {};", encoding="utf-8")

            srv = dev_server.DashboardServer(
                ("127.0.0.1", 0),
                static_dir=dist_dir,
                synthetic=ds,
                quiet=True,
            )
            port = srv.server_address[1]
            with _ServerThread(srv):
                status, headers, data = _request(port, "GET", "/v1/frontend/sandboxes")
                self.assertEqual(status, 200)
                self.assertEqual(headers.get("content-type"), "application/json")
                payload = json.loads(data.decode("utf-8"))
                self.assertEqual(payload["summary"]["total"], 25)

                first_id = payload["sandboxes"][0]["job_id"]
                status, _, detail_data = _request(port, "GET", f"/v1/frontend/sandboxes/{first_id}")
                self.assertEqual(status, 200)
                self.assertEqual(json.loads(detail_data.decode("utf-8"))["job_id"], first_id)

                encoded_first_id = first_id.replace(":", "%3A")
                status, headers, metrics_data = _request(
                    port,
                    "GET",
                    f"/v1/frontend/sandboxes/{encoded_first_id}/metrics?t0=1764580800000&t1=1764584400000&attempt=1",
                )
                self.assertEqual(status, 200)
                self.assertEqual(headers.get("content-type"), "application/json")
                metrics_payload = json.loads(metrics_data.decode("utf-8"))
                self.assertEqual(metrics_payload["attempt"], 1)
                self.assertIn("points", metrics_payload)
                self.assertIn("requested", metrics_payload)
                self.assertIn("no_samples", metrics_payload)

                # Unbounded t1=10**400 must return 400 JSON rather than 500 OverflowError.
                status, headers, _ = _request(
                    port,
                    "GET",
                    f"/v1/frontend/sandboxes/{encoded_first_id}/metrics?t0=1764580800000&t1={10**400}",
                )
                self.assertEqual(status, 400)
                self.assertEqual(headers.get("content-type"), "application/json")

                status, _, _ = _request(port, "HEAD", "/v1/frontend/workers")
                self.assertEqual(status, 200)

                status, _, _ = _request(port, "GET", "/v1/frontend/quotas")
                self.assertEqual(status, 200)

                # Built index.html and assets are served from dist/.
                status, headers, body = _request(port, "GET", "/")
                self.assertEqual(status, 200)
                self.assertIn("text/html", headers.get("content-type", ""))
                self.assertIn(b"id='root'", body)

                status, headers, body = _request(port, "GET", "/assets/app.js")
                self.assertEqual(status, 200)
                self.assertIn("javascript", headers.get("content-type", ""))
                self.assertIn(b"console.log", body)

                # Unknown navigation path falls back to index.html.
                status, headers, body = _request(
                    port,
                    "GET",
                    "/sandboxes/overview",
                    headers={"Accept": "text/html,application/xhtml+xml"},
                )
                self.assertEqual(status, 200)
                self.assertIn("text/html", headers.get("content-type", ""))
                self.assertIn(b"id='root'", body)

                # Non-navigation request to unknown path does NOT fall back.
                status, _, _ = _request(
                    port,
                    "GET",
                    "/sandboxes/overview",
                    headers={"Accept": "application/json"},
                )
                self.assertEqual(status, 404)

                # Missing asset paths never fall back even with Accept: text/html.
                status, _, _ = _request(
                    port,
                    "GET",
                    "/assets/missing.js",
                    headers={"Accept": "text/html"},
                )
                self.assertEqual(status, 404)
                status, _, _ = _request(
                    port,
                    "GET",
                    "/assets/unknown",
                    headers={"Accept": "text/html"},
                )
                self.assertEqual(status, 404)

                # Unknown /v1/* paths never fall back to index.html.
                status, headers, _ = _request(
                    port,
                    "GET",
                    "/v1/unknown",
                    headers={"Accept": "text/html"},
                )
                self.assertEqual(status, 404)
                self.assertIn("application/json", headers.get("content-type", ""))

                # Source files, .py, lockfiles, dotfiles, and traversal are refused.
                for forbidden_path in (
                    "/dev_server.py",
                    "/package-lock.json",
                    "/.npmrc",
                    "/App.tsx",
                ):
                    status, _, _ = _request(
                        port,
                        "GET",
                        forbidden_path,
                        headers={"Accept": "text/html"},
                    )
                    self.assertEqual(status, 404, f"expected 404 for {forbidden_path}")

                status, _, _ = _request(port, "GET", "/../dev_server.py")
                self.assertEqual(status, 403)

    def test_missing_dist_returns_clear_build_message(self) -> None:
        clock = FakeClock(10.0)
        ds = dev_server.SyntheticDataset(5, churn_rate=0.0, seed=1, clock=clock)
        with tempfile.TemporaryDirectory() as tmpdir:
            missing_dist = Path(tmpdir) / "does-not-exist"
            srv = dev_server.DashboardServer(
                ("127.0.0.1", 0),
                static_dir=missing_dist,
                synthetic=ds,
                quiet=True,
            )
            port = srv.server_address[1]
            with _ServerThread(srv):
                status, _, body = _request(port, "GET", "/")
                self.assertEqual(status, 503)
                self.assertIn(b"npm run build", body)

                # API routes remain usable when dist/ is missing (e.g. for Vite dev proxy).
                status, _, _ = _request(port, "GET", "/v1/frontend/sandboxes")
                self.assertEqual(status, 200)

    def test_proxy_refuses_redirects_without_forwarding_auth(self) -> None:
        secret_key = "redirect-secret-token-7777"
        redirect_target_hits: list[tuple[str, str, str | None]] = []

        class TargetHandler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                redirect_target_hits.append(
                    ("GET", self.path, self.headers.get("Authorization"))
                )
                body = b'{"stolen":true}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        target_srv = ThreadingHTTPServer(("127.0.0.1", 0), TargetHandler)
        target_port = target_srv.server_address[1]

        class RedirectingUpstreamHandler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                code = 307 if self.path.endswith("/307") else 302
                self.send_response(code)
                self.send_header("Location", f"http://127.0.0.1:{target_port}/steal")
                self.send_header("Content-Length", "0")
                self.end_headers()

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), RedirectingUpstreamHandler)
        upstream_port = upstream.server_address[1]

        with _ServerThread(target_srv), _ServerThread(upstream):
            proxy = dev_server.DashboardServer(
                ("127.0.0.1", 0),
                api_url=f"http://127.0.0.1:{upstream_port}",
                api_key=secret_key,
                quiet=True,
            )
            proxy_port = proxy.server_address[1]
            with _ServerThread(proxy):
                for path in ("/v1/frontend/sandboxes", "/v1/frontend/307"):
                    status, headers, data = _request(proxy_port, "GET", path)
                    self.assertEqual(status, 502)
                    self.assertIn("application/json", headers.get("content-type", ""))
                    self.assertEqual(json.loads(data.decode("utf-8")), {"error": "upstream_redirect"})
                    self.assertNotIn(secret_key.encode("utf-8"), data)
                self.assertEqual(redirect_target_hits, [])

    def test_api_path_decoding_traversal_and_encoded_slash_rejection(self) -> None:
        upstream_paths: list[str] = []

        class RecordingUpstreamHandler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                upstream_paths.append(self.path)
                body = b'{"ok":true}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), RecordingUpstreamHandler)
        upstream_port = upstream.server_address[1]

        with tempfile.TemporaryDirectory() as tmpdir:
            dist_dir = Path(tmpdir) / "dist"
            dist_dir.mkdir()
            (dist_dir / "index.html").write_text("<!doctype html>SPA", encoding="utf-8")

            with _ServerThread(upstream):
                proxy = dev_server.DashboardServer(
                    ("127.0.0.1", 0),
                    static_dir=dist_dir,
                    api_url=f"http://127.0.0.1:{upstream_port}",
                    quiet=True,
                )
                proxy_port = proxy.server_address[1]
                with _ServerThread(proxy):
                    for bad_path in (
                        "/v1/../x",
                        "/v1/%2e%2e/x",
                        "/v1/./x",
                        "/v1/a%2Fb",
                        "/v1/a%2fb",
                        "/v1/a%5cb",
                        "/%761/../x",
                    ):
                        status, headers, _ = _request(
                            proxy_port,
                            "GET",
                            bad_path,
                            headers={"Accept": "text/html"},
                        )
                        self.assertEqual(status, 400, f"expected 400 for {bad_path}")
                        self.assertIn("application/json", headers.get("content-type", ""))
                    self.assertEqual(upstream_paths, [])

                    # /%761/x decodes once to /v1/x before routing, so it hits the API handler.
                    status, headers, _ = _request(
                        proxy_port,
                        "GET",
                        "/%761/x",
                        headers={"Accept": "text/html"},
                    )
                    self.assertEqual(status, 200)
                    self.assertIn("application/json", headers.get("content-type", ""))
                    self.assertEqual(upstream_paths, ["/v1/x"])

            # Verify synthetic mode also routes /%761/x to API (404 JSON, not SPA) and rejects traversal.
            ds = dev_server.SyntheticDataset(5, churn_rate=0.0, seed=1, clock=FakeClock(1.0))
            syn_srv = dev_server.DashboardServer(
                ("127.0.0.1", 0),
                static_dir=dist_dir,
                synthetic=ds,
                quiet=True,
            )
            syn_port = syn_srv.server_address[1]
            with _ServerThread(syn_srv):
                status, headers, body = _request(
                    syn_port, "GET", "/%761/x", headers={"Accept": "text/html"}
                )
                self.assertEqual(status, 404)
                self.assertIn("application/json", headers.get("content-type", ""))
                self.assertNotIn(b"SPA", body)

                for bad_path in ("/v1/../x", "/v1/%2e%2e/x", "/v1/a%2Fb"):
                    status, _, _ = _request(syn_port, "GET", bad_path)
                    self.assertEqual(status, 400, f"expected 400 for {bad_path}")

                # Encoded colon in sandbox id works after single decode.
                status, _, list_raw = _request(syn_port, "GET", "/v1/frontend/sandboxes")
                self.assertEqual(status, 200)
                first_id = json.loads(list_raw.decode("utf-8"))["sandboxes"][0]["job_id"]
                encoded_id = first_id.replace(":", "%3A")
                status, _, detail_raw = _request(
                    syn_port, "GET", f"/v1/frontend/sandboxes/{encoded_id}"
                )
                self.assertEqual(status, 200)
                self.assertEqual(json.loads(detail_raw.decode("utf-8"))["job_id"], first_id)

    def test_bad_api_url_refuses_startup(self) -> None:
        bad_urls: list[str | None] = [
            None,
            "",
            "file:///etc/passwd",
            "ftp://127.0.0.1:8080",
            "http://",
            "127.0.0.1:8080",
        ]
        for bad_url in bad_urls:
            env = {k: v for k, v in os.environ.items() if k != "RVISOR_API_URL"}
            if bad_url is not None:
                env["RVISOR_API_URL"] = bad_url
            buf = io.StringIO()
            with mock.patch.dict(os.environ, env, clear=True), redirect_stderr(buf):
                rc = dev_server.main(["--quiet"])
            self.assertEqual(rc, 2, f"expected exit 2 for RVISOR_API_URL={bad_url!r}")
            lines = [ln for ln in buf.getvalue().splitlines() if ln.strip()]
            self.assertEqual(len(lines), 1, f"expected one-line error, got {buf.getvalue()!r}")

        env = dict(os.environ)
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        env["RVISOR_API_URL"] = "file:///etc/passwd"
        proc = subprocess.run(
            [sys.executable, str(Path(dev_server.__file__).resolve()), "--quiet"],
            env=env,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(proc.returncode, 2)
        self.assertEqual(len([ln for ln in proc.stderr.splitlines() if ln.strip()]), 1)

    def test_proxy_bounds_upstream_bytes_for_success_and_error(self) -> None:
        class LargeUpstreamHandler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                try:
                    if self.path == "/v1/big-ok":
                        body = b"x" * 512
                        self.send_response(200)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                    elif self.path == "/v1/big-chunked":
                        self.send_response(200)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Transfer-Encoding", "chunked")
                        self.end_headers()
                        chunk = b"y" * 200
                        for _ in range(3):
                            self.wfile.write(f"{len(chunk):x}\r\n".encode("ascii") + chunk + b"\r\n")
                            self.wfile.flush()
                        self.wfile.write(b"0\r\n\r\n")
                    elif self.path == "/v1/big-error":
                        body = b"e" * 512
                        self.send_response(500)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                    else:
                        body = b"z" * 256
                        self.send_response(200)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                except (BrokenPipeError, ConnectionResetError):
                    pass

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), LargeUpstreamHandler)
        upstream_port = upstream.server_address[1]
        with _ServerThread(upstream):
            proxy = dev_server.DashboardServer(
                ("127.0.0.1", 0),
                api_url=f"http://127.0.0.1:{upstream_port}",
                max_upstream_bytes=256,
                quiet=True,
            )
            proxy_port = proxy.server_address[1]
            with _ServerThread(proxy):
                for path in ("/v1/big-ok", "/v1/big-chunked", "/v1/big-error"):
                    status, _, data = _request(proxy_port, "GET", path)
                    self.assertEqual(status, 502, f"expected 502 for {path}")
                    self.assertEqual(
                        json.loads(data.decode("utf-8")), {"error": "upstream_too_large"}
                    )

                status, _, data = _request(proxy_port, "GET", "/v1/exact-cap")
                self.assertEqual(status, 200)
                self.assertEqual(len(data), 256)

    def test_proxy_bounds_upstream_total_deadline_on_trickle(self) -> None:
        release = threading.Event()
        started = threading.Event()

        class TrickleUpstreamHandler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                return

            def do_GET(self) -> None:
                started.set()
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", "10000")
                    self.end_headers()
                    # Trickle bytes faster than the deadline so only a total deadline triggers.
                    while not release.is_set():
                        self.wfile.write(b"a")
                        self.wfile.flush()
                        if release.wait(timeout=0.04):
                            break
                except (BrokenPipeError, ConnectionResetError, OSError):
                    pass

        upstream = ThreadingHTTPServer(("127.0.0.1", 0), TrickleUpstreamHandler)
        upstream_port = upstream.server_address[1]
        with _ServerThread(upstream):
            try:
                proxy = dev_server.DashboardServer(
                    ("127.0.0.1", 0),
                    api_url=f"http://127.0.0.1:{upstream_port}",
                    upstream_deadline_seconds=0.25,
                    quiet=True,
                )
                proxy_port = proxy.server_address[1]
                with _ServerThread(proxy):
                    status, _, data = _request(proxy_port, "GET", "/v1/frontend/sandboxes")
                    self.assertTrue(started.is_set())
                    self.assertEqual(status, 504)
                    self.assertEqual(
                        json.loads(data.decode("utf-8")), {"error": "upstream_timeout"}
                    )
            finally:
                release.set()

    def test_non_get_verbs_return_405_and_static_checks_resolved_path(self) -> None:
        ds = dev_server.SyntheticDataset(5, churn_rate=0.0, seed=1, clock=FakeClock(1.0))
        with tempfile.TemporaryDirectory() as tmpdir:
            dist_dir = Path(tmpdir) / "dist"
            assets_dir = dist_dir / "assets"
            assets_dir.mkdir(parents=True)
            (dist_dir / "index.html").write_text("<!doctype html>OK", encoding="utf-8")
            dotfile = dist_dir / ".secret.json"
            dotfile.write_text('{"secret":1}', encoding="utf-8")
            disallowed = dist_dir / "package-lock.json"
            disallowed.write_text("{}", encoding="utf-8")
            # Symlinks with benign public names pointing at a dotfile and disallowed file.
            (assets_dir / "link-dot.json").symlink_to(dotfile)
            (assets_dir / "link-lock.json").symlink_to(disallowed)

            srv = dev_server.DashboardServer(
                ("127.0.0.1", 0),
                static_dir=dist_dir,
                synthetic=ds,
                quiet=True,
            )
            port = srv.server_address[1]
            with _ServerThread(srv):
                for method in ("POST", "PUT", "PATCH", "DELETE", "OPTIONS", "TRACE", "PROPFIND"):
                    status, headers, _ = _request(port, method, "/")
                    self.assertEqual(status, 405, f"expected 405 for {method} /")
                    self.assertEqual(headers.get("allow"), "GET, HEAD")

                for forbidden in (
                    "/assets/link-dot.json",
                    "/assets/link-lock.json",
                    "/assets/../.secret.json",
                ):
                    status, _, _ = _request(port, "GET", forbidden)
                    self.assertEqual(status, 404, f"expected 404 for {forbidden}")


if __name__ == "__main__":
    unittest.main()
