"""Unit tests for `dashboard/dev_server.py` (stdlib unittest, port 0 only)."""

from __future__ import annotations

import http.client
import json
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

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
        self.thread = threading.Thread(target=server.serve_forever, daemon=True)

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


if __name__ == "__main__":
    unittest.main()
