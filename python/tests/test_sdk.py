"""Unit and loopback integration tests for the zero-dependency rvisor Python SDK.

Shared-machine isolation:
- Ephemeral loopback sockets (`127.0.0.1:0`) only.
- Zero external runtime dependencies (pure Python 3.10+ stdlib).
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import socket
import threading
import time
from typing import Any
import unittest

from rvisor import rvisor
from rvisor.client import resolve_api_key, resolve_api_url
from rvisor.types import (
    CreateMode,
    ExitReason,
    JobTier,
    PreemptionOutcome,
    SandboxInfo,
    SnapshotMode,
    TerminateOutcome,
    WorkerInfo,
    parse_kv_lines,
)


class _MockControlPlane:
    """In-process Issue #4 HTTP API v1 server on an ephemeral loopback port."""

    def __init__(
        self,
        *,
        strict_g1: bool = False,
        api_key: str | None = None,
        plaintext_mode: bool = False,
        legacy_sandbox_id: bool = False,
        close_after_first: bool = False,
    ) -> None:
        self.strict_g1 = strict_g1
        self.api_key = api_key
        self.plaintext_mode = plaintext_mode
        self.legacy_sandbox_id = legacy_sandbox_id
        self.close_after_first = close_after_first

        self._lock = threading.Lock()
        self._next_seq = 1
        self._next_snap = 1
        self.sandboxes: dict[str, dict[str, Any]] = {}
        self.idempotency: dict[str, str] = {}
        self.requests: list[dict[str, Any]] = []
        self.accepted_connections = 0
        self._request_count = 0

        parent = self

        class CountingHTTPServer(ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

            def get_request(self) -> tuple[socket.socket, Any]:
                sock, addr = super().get_request()
                with parent._lock:
                    parent.accepted_connections += 1
                return sock, addr

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            disable_nagle_algorithm = True

            def log_message(self, format: str, *args: Any) -> None:
                pass

            def _send(
                self,
                status: int,
                body: bytes,
                content_type: str = "application/json",
                *,
                force_close: bool = False,
            ) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(body)))
                if force_close:
                    self.send_header("Connection", "close")
                    self.close_connection = True
                else:
                    self.send_header("Connection", "keep-alive")
                self.end_headers()
                self.wfile.write(body)

            def _send_json(self, status: int, obj: Any, *, force_close: bool = False) -> None:
                raw = json.dumps(obj, separators=(",", ":")).encode("utf-8")
                self._send(status, raw, "application/json", force_close=force_close)

            def _send_text(self, status: int, text: str, *, force_close: bool = False) -> None:
                self._send(status, text.encode("utf-8"), "text/plain; charset=utf-8", force_close=force_close)

            def _read_body(self) -> bytes:
                cl = int(self.headers.get("Content-Length", "0"))
                return self.rfile.read(cl) if cl > 0 else b""

            def _check_auth(self) -> bool:
                if parent.api_key is None:
                    return True
                expected = f"Bearer {parent.api_key}"
                if self.headers.get("Authorization") != expected:
                    self._send_json(401, {"error": "unauthorized", "message": "invalid API key"})
                    return False
                return True

            def _record(self, method: str, path: str, body: bytes) -> bool:
                with parent._lock:
                    parent._request_count += 1
                    count = parent._request_count
                    parent.requests.append(
                        {
                            "method": method,
                            "path": path,
                            "headers": {k.lower(): v for k, v in self.headers.items()},
                            "body": body.decode("utf-8", errors="replace"),
                        }
                    )
                return parent.close_after_first and count == 1

            def _sandbox_wire(self, sb: dict[str, Any]) -> dict[str, Any]:
                out = dict(sb)
                if parent.legacy_sandbox_id:
                    out["sandbox_id"] = out.pop("job_id")
                return out

            def do_GET(self) -> None:
                path = self.path.split("?", 1)[0]
                force_close = self._record("GET", self.path, b"")

                if path == "/healthz":
                    if parent.plaintext_mode:
                        self._send_text(200, "ok\n", force_close=force_close)
                    else:
                        self._send_json(200, {"status": "ok"}, force_close=force_close)
                    return

                if not self._check_auth():
                    return

                if path == "/v1/sandboxes":
                    with parent._lock:
                        items = [self._sandbox_wire(s) for s in parent.sandboxes.values()]
                    self._send_json(200, {"sandboxes": items}, force_close=force_close)
                    return

                if path == "/v1/workers":
                    with parent._lock:
                        active = sum(1 for s in parent.sandboxes.values() if s["state"] == "running")
                    worker: dict[str, Any] = {
                        "worker_id": 1,
                        "state": "ready",
                        "endpoint": "sim://worker-1",
                        "arch": "x86_64",
                        "reclaimable": False,
                        "draining": False,
                        "cpu_millis_total": 4000,
                        "cpu_millis_available": 4000,
                        "memory_mib_total": 4096,
                        "memory_mib_available": 4096,
                        "capacity": 64,
                        "lease_term": 1,
                    }
                    if parent.legacy_sandbox_id:
                        worker["active_sandboxes"] = active
                    else:
                        worker["active_jobs"] = active
                    self._send_json(200, {"workers": [worker]}, force_close=force_close)
                    return

                if path.startswith("/v1/sandboxes/"):
                    jid = path.removeprefix("/v1/sandboxes/")
                    with parent._lock:
                        sb = parent.sandboxes.get(jid)
                    if sb is None:
                        self._send_json(404, {"error": "not_found", "message": f"sandbox {jid} not found"})
                        return
                    if parent.plaintext_mode:
                        lines = [f"job_id={sb['job_id']}", f"state={sb['state']}"]
                        if sb.get("exit"):
                            lines.append(f"exit_code={sb['exit']['exit_code']}")
                            lines.append(f"exit_count={sb['exit']['exit_count']}")
                        self._send_text(200, "\n".join(lines) + "\n", force_close=force_close)
                    else:
                        self._send_json(200, self._sandbox_wire(sb), force_close=force_close)
                    return

                self._send_json(404, {"error": "not_found", "message": "unknown path"})

            def do_POST(self) -> None:
                body = self._read_body()
                path = self.path.split("?", 1)[0]
                force_close = self._record("POST", self.path, body)

                if not self._check_auth():
                    return

                payload: dict[str, Any] = json.loads(body.decode("utf-8")) if body else {}

                if path == "/v1/sandboxes":
                    req_id = payload.get("request_id") or self.headers.get("Idempotency-Key") or ""
                    mode = payload.get("mode", "create")
                    with parent._lock:
                        if req_id and req_id in parent.idempotency:
                            existing = parent.sandboxes[parent.idempotency[req_id]]
                            self._send_json(200, self._sandbox_wire(existing), force_close=force_close)
                            return

                        if mode == "resume":
                            jid = payload.get("job_id") or payload.get("sandbox_id")
                            sb = parent.sandboxes.get(jid)
                            if sb is None:
                                self._send_json(404, {"error": "not_found", "message": "missing resume target"})
                                return
                            sb["state"] = "running"
                            sb["attempt"] = sb.get("attempt", 1) + 1
                            sb.pop("exit", None)
                            if req_id:
                                parent.idempotency[req_id] = jid
                            self._send_json(201, self._sandbox_wire(sb), force_close=force_close)
                            return

                        seq = parent._next_seq
                        parent._next_seq += 1
                        jid = f"0:{seq}"
                        sb = {
                            "job_id": jid,
                            "state": "running",
                            "worker_id": 1,
                            "attempt": 1,
                            "epoch": 1,
                            "control_endpoint": f"sim://worker-1/{jid}",
                            "tier": payload.get("tier", "general"),
                            "preemption_outcome": payload.get("preemption_outcome", "move"),
                            "image": payload.get("image"),
                            "spec_digest": payload.get("spec_digest"),
                            "image_digest": payload.get("image_digest"),
                            "manifest_digest": payload.get("manifest_digest"),
                        }
                        parent.sandboxes[jid] = sb
                        if req_id:
                            parent.idempotency[req_id] = jid

                    if parent.plaintext_mode:
                        self._send_text(201, f"job_id={jid}\nstate=running\nworker_id=1\n", force_close=force_close)
                    else:
                        self._send_json(201, self._sandbox_wire(sb), force_close=force_close)
                    return

                if path.startswith("/v1/sandboxes/"):
                    rest = path.removeprefix("/v1/sandboxes/")
                    parts = rest.split("/", 1)
                    if len(parts) != 2:
                        self._send_json(404, {"error": "not_found", "message": "unknown sandbox action"})
                        return
                    jid, action = parts
                    with parent._lock:
                        sb = parent.sandboxes.get(jid)
                    if sb is None:
                        self._send_json(404, {"error": "not_found", "message": f"sandbox {jid} not found"})
                        return

                    if action == "terminate":
                        with parent._lock:
                            if sb.get("exit") is not None:
                                status = "already_exited"
                            else:
                                sb["state"] = "exited"
                                sb["exit"] = {
                                    "reason": "exited",
                                    "exit_code": 0,
                                    "exited_at_unix_ms": int(time.time() * 1000),
                                    "exit_count": 1,
                                }
                                status = "delivered"
                        id_key = "sandbox_id" if parent.legacy_sandbox_id else "job_id"
                        self._send_json(200, {id_key: jid, "status": status}, force_close=force_close)
                        return

                    if parent.strict_g1 and action in ("exec", "snapshot", "fork"):
                        self._send_json(
                            501,
                            {"error": "not_implemented", "message": f"{action} not enabled in G1"},
                        )
                        return

                    if action == "exec":
                        cmd = payload.get("cmd", [])
                        stdout = (" ".join(cmd[1:]) + "\n") if cmd and cmd[0] == "echo" else ""
                        snap_id = None
                        if payload.get("snapshot"):
                            with parent._lock:
                                snap_id = f"snap-{parent._next_snap}"
                                parent._next_snap += 1
                        self._send_json(
                            200,
                            {
                                "exit_code": 0,
                                "stdout": stdout,
                                "stderr": "",
                                "snapshot_id": snap_id,
                            },
                        )
                        return

                    if action == "snapshot":
                        with parent._lock:
                            n = parent._next_snap
                            parent._next_snap += 1
                        snap_id = f"snap-{n}"
                        digest = f"{n:064x}"
                        self._send_json(200, {"snapshot_id": snap_id, "manifest_digest": digest})
                        return

                    if action == "fork":
                        with parent._lock:
                            seq = parent._next_seq
                            parent._next_seq += 1
                            new_id = f"0:{seq}"
                            child = dict(sb)
                            child["job_id"] = new_id
                            child["state"] = "running"
                            child.pop("exit", None)
                            if payload.get("tier"):
                                child["tier"] = payload["tier"]
                            parent.sandboxes[new_id] = child
                        self._send_json(201, self._sandbox_wire(child))
                        return

                self._send_json(404, {"error": "not_found", "message": "unknown path"})

        self._server = CountingHTTPServer(("127.0.0.1", 0), Handler)
        host, port = self._server.server_address
        self.url = f"http://{host}:{port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=3.0)


class TestTypesAndConfig(unittest.TestCase):
    def test_env_resolution_precedence(self) -> None:
        env = {
            "RVISOR_API_URL": "http://primary:1",
            "RVISOR_GATEWAY_URL": "http://gateway:2",
            "RVISOR_PLATFORM_GATEWAY_URL": "http://legacy:3",
            "RVISOR_API_KEY": "secret-1",
        }
        self.assertEqual(resolve_api_url(None, env), "http://primary:1")
        self.assertEqual(resolve_api_url("http://explicit:9", env), "http://explicit:9")
        self.assertEqual(resolve_api_key(None, env), "secret-1")

        env.pop("RVISOR_API_URL")
        self.assertEqual(resolve_api_url(None, env), "http://gateway:2")
        env.pop("RVISOR_GATEWAY_URL")
        self.assertEqual(resolve_api_url(None, env), "http://legacy:3")
        env.pop("RVISOR_PLATFORM_GATEWAY_URL")
        with self.assertRaises(rvisor.ConfigurationError):
            resolve_api_url(None, env)

    def test_types_aliases_and_kv_parser(self) -> None:
        sb = SandboxInfo.from_dict({"sandbox_id": "2:99", "state": "running", "tier": "spot"})
        self.assertEqual(sb.id, "2:99")
        self.assertEqual(sb.job_id, "2:99")
        self.assertEqual(sb.sandbox_id, "2:99")
        self.assertEqual(sb.tier, JobTier.SPOT)

        w1 = WorkerInfo.from_dict({"worker_id": 1, "state": "ready", "active_jobs": 4})
        self.assertEqual(w1.active_jobs, 4)
        self.assertEqual(w1.active_sandboxes, 4)

        w2 = WorkerInfo.from_dict({"worker_id": 2, "state": "ready", "active_sandboxes": 3})
        self.assertEqual(w2.active_jobs, 3)

        kv = parse_kv_lines("job_id=0:7\nstate=exited\nexit_code=0\nexit_count=1\n")
        self.assertEqual(kv["job_id"], "0:7")
        sb_kv = SandboxInfo.from_kv_text("sandbox_id=0:8\nstate=exited\nexit_code=0\nexit_count=1\n")
        self.assertEqual(sb_kv.job_id, "0:8")
        self.assertIsNotNone(sb_kv.exit)
        assert sb_kv.exit is not None
        self.assertEqual(sb_kv.exit.exit_code, 0)
        self.assertEqual(sb_kv.exit.exit_count, 1)
        self.assertEqual(sb_kv.exit.reason, ExitReason.EXITED)

    def test_image_builders_and_validation(self) -> None:
        img = rvisor.Image.ubuntu_slim()
        self.assertEqual(img.name, "ubuntu-slim:latest")

        cold = rvisor.Image.cold_boot(spec_digest="a" * 64, image_digest="b" * 64)
        self.assertEqual(cold.spec_digest, "a" * 64)
        self.assertEqual(cold.image_digest, "b" * 64)

        snap = rvisor.Snapshot(snapshot_id="snap-1", manifest_digest="c" * 64)
        from_snap = rvisor.Image.from_snapshot(snap)
        self.assertEqual(from_snap.manifest_digest, "c" * 64)

        with self.assertRaises(ValueError):
            rvisor.Image.from_digest("not-hex")


class TestSdkModalSurfaceAndTransport(unittest.TestCase):
    def setUp(self) -> None:
        self._old_url = os.environ.get("RVISOR_API_URL")
        self._old_key = os.environ.get("RVISOR_API_KEY")
        rvisor.reset_default_client()

    def tearDown(self) -> None:
        rvisor.reset_default_client()
        if self._old_url is None:
            os.environ.pop("RVISOR_API_URL", None)
        else:
            os.environ["RVISOR_API_URL"] = self._old_url
        if self._old_key is None:
            os.environ.pop("RVISOR_API_KEY", None)
        else:
            os.environ["RVISOR_API_KEY"] = self._old_key

    def test_modal_ergonomics_full_lifecycle_and_keep_alive(self) -> None:
        srv = _MockControlPlane(api_key="dev-secret")
        try:
            os.environ["RVISOR_API_URL"] = srv.url
            os.environ["RVISOR_API_KEY"] = "dev-secret"

            self.assertTrue(rvisor.health().ok)
            workers = rvisor.workers()
            self.assertEqual(len(workers), 1)
            self.assertEqual(workers[0].worker_id, 1)

            # Zero-arg Sandbox() construction + context manager cleanup.
            with rvisor.Sandbox() as sb0:
                self.assertEqual(sb0.id, "0:1")
                self.assertEqual(sb0.job_id, "0:1")
                self.assertIsNone(sb0.poll())
            exited0 = sb0.wait(timeout=2.0)
            self.assertIsNotNone(exited0.exit)
            assert exited0.exit is not None
            self.assertEqual(exited0.exit.exit_code, 0)
            self.assertEqual(exited0.exit.exit_count, 1)
            self.assertEqual(sb0.poll(), 0)

            # Explicit create with idempotent retry, cold-boot digest, spot tier.
            req_id = rvisor.generate_request_id()
            sb1 = rvisor.Sandbox.create(
                image=rvisor.Image.cold_boot(spec_digest="1" * 64, image_digest="2" * 64),
                tier=JobTier.SPOT,
                preemption_outcome=PreemptionOutcome.STOP,
                cpu_millis=500,
                memory_mib=256,
                request_id=req_id,
            )
            sb1_retry = rvisor.Sandbox.create(request_id=req_id)
            self.assertEqual(sb1.id, sb1_retry.id)

            # Exec, snapshot, Sandbox(image=snap), fork, list, from_id, resume.
            res = sb1.exec("echo", "hello", "world", env={"K": "V"}, workdir="/work", snapshot=True)
            self.assertTrue(res.ok)
            self.assertEqual(res.stdout, "hello world\n")
            self.assertEqual(res.snapshot_id, "snap-1")

            snap = sb1.snapshot(mode=SnapshotMode.TEMPLATE)
            self.assertEqual(snap.snapshot_id, "snap-2")

            from_snap = rvisor.Sandbox(image=snap)
            self.assertEqual(from_snap.info.manifest_digest, snap.manifest_digest)

            forked = sb1.fork(tier="spot")
            self.assertNotEqual(forked.id, sb1.id)

            attached = rvisor.Sandbox.from_id(sb1.id)
            self.assertEqual(attached.id, sb1.id)

            all_sbs = rvisor.Sandbox.list()
            self.assertGreaterEqual(len(all_sbs), 4)

            term1 = sb1.terminate(grace_ms=5000)
            self.assertEqual(term1.status, TerminateOutcome.DELIVERED)
            term2 = sb1.terminate()
            self.assertEqual(term2.status, TerminateOutcome.ALREADY_EXITED)

            resumed = rvisor.Sandbox.resume(sb1.id)
            self.assertEqual(resumed.id, sb1.id)
            self.assertEqual(resumed.state, "running")

            # 404 raises NotFoundError.
            with self.assertRaises(rvisor.NotFoundError) as ctx:
                rvisor.Sandbox.from_id("0:999999")
            self.assertEqual(ctx.exception.status, 404)

            # All sequential operations reused a single keep-alive TCP connection!
            self.assertEqual(srv.accepted_connections, 1)
        finally:
            srv.close()

    def test_app_context_manager_and_decorator_cleanup(self) -> None:
        srv = _MockControlPlane()
        try:
            os.environ["RVISOR_API_URL"] = srv.url

            created_ids: list[str] = []
            app = rvisor.App("e2e-demo")
            with app.run():
                sb = rvisor.Sandbox(image=rvisor.Image.ubuntu_slim())
                created_ids.append(sb.id)
                self.assertEqual(sb.state, "running")

            # Exiting `with app.run():` automatically terminates tracked sandboxes.
            final = rvisor.Sandbox.from_id(created_ids[0])
            self.assertTrue(final.info.is_exited)

            # `@rvisor.App("decorated")` decorator ergonomics.
            @rvisor.App("decorated")
            def run_job() -> str:
                sb = rvisor.Sandbox()
                return sb.id

            decorated_id = run_job()
            self.assertTrue(rvisor.Sandbox.from_id(decorated_id).info.is_exited)
        finally:
            srv.close()

    def test_strict_g1_501_and_legacy_plaintext_compatibility(self) -> None:
        srv_strict = _MockControlPlane(strict_g1=True, legacy_sandbox_id=True)
        try:
            os.environ["RVISOR_API_URL"] = srv_strict.url
            rvisor.reset_default_client()
            sb = rvisor.Sandbox()
            with self.assertRaises(rvisor.UnsupportedOperationError):
                sb.exec("echo", "hi")
            with self.assertRaises(rvisor.UnsupportedOperationError):
                sb.snapshot()
            with self.assertRaises(rvisor.UnsupportedOperationError):
                sb.fork()
            workers = rvisor.workers()
            self.assertEqual(workers[0].active_jobs, 1)
        finally:
            srv_strict.close()

        srv_kv = _MockControlPlane(plaintext_mode=True)
        try:
            with rvisor.connect(srv_kv.url) as client:
                self.assertTrue(client.health().ok)
                info = client.create_sandbox()
                self.assertEqual(info.job_id, "0:1")
                got = client.get_sandbox("0:1")
                self.assertEqual(got.job_id, "0:1")
        finally:
            srv_kv.close()

    def test_stale_socket_reconnect_and_thread_safety(self) -> None:
        srv = _MockControlPlane(close_after_first=True)
        try:
            with rvisor.connect(srv.url) as client:
                self.assertTrue(client.health().ok)
                # Server closed connection after request 1; client reconnects transparently.
                self.assertTrue(client.health().ok)
                self.assertEqual(srv.accepted_connections, 2)

                # Multi-threaded concurrent pool reuse.
                def worker(_: int) -> bool:
                    for _ in range(15):
                        if not client.health().ok:
                            return False
                    return True

                with ThreadPoolExecutor(max_workers=6) as ex:
                    results = list(ex.map(worker, range(6)))
                self.assertTrue(all(results))
                self.assertLessEqual(srv.accepted_connections, 10)
        finally:
            srv.close()


if __name__ == "__main__":
    unittest.main()
