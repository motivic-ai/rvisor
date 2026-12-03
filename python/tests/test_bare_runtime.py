"""Unit and mock-HTTP tests for `runtime: rvisor | bare` (#603) in the Python SDK."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import unittest

import rvisor
from rvisor.ids import format_job_id
from rvisor import ApiError, Client, JobRuntime, PreemptionOutcome, Sandbox, SandboxInfo

SPEC_HEX = "22" * 32
ADMIN_KEY = "rvk_py_bare_admin"
TENANT_KEY = "rvk_py_bare_tenant"


class _FakeRpc:
    """Stub RpcTransport that records any unexpected RVRP calls."""

    def __init__(self) -> None:
        self.calls: list[str] = []

    def create_sandbox(self, **kwargs):  # type: ignore[no-untyped-def]
        self.calls.append("create_sandbox")
        return SandboxInfo(job_id="job-0000000000000033", state="pending")

    def restore_sandbox(self, **kwargs):  # type: ignore[no-untyped-def]
        self.calls.append("restore_sandbox")
        return SandboxInfo(job_id="job-0000000000000033", state="pending")

    def close(self) -> None:
        pass


class _BareApiState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.next_seq = 1
        self.sandboxes: dict[str, dict[str, object]] = {}
        self.last_create_payload: dict[str, object] | None = None


def _make_handler(state: _BareApiState):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            pass

        def _send_json(self, status: int, body: dict[str, object]) -> None:
            raw = json.dumps(body).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_POST(self) -> None:
            path = self.path.split("?", 1)[0]
            if path != "/v1/sandboxes":
                self._send_json(404, {"error": "not_found", "message": "not found"})
                return
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            payload = json.loads(raw.decode("utf-8"))
            auth = (self.headers.get("Authorization") or "").strip()
            runtime = payload.get("runtime", "rvisor")
            with state.lock:
                state.last_create_payload = payload
                if runtime == "bare":
                    if auth != f"Bearer {ADMIN_KEY}":
                        self._send_json(
                            403,
                            {
                                "error": "forbidden_runtime",
                                "message": "runtime `bare` requires admin key",
                            },
                        )
                        return
                    spec = payload.get("spec_digest")
                    po = payload.get("preemption_outcome")
                    if not spec or spec == "00" * 32 or (po is not None and po != "terminate"):
                        self._send_json(
                            400,
                            {"error": "invalid_request", "message": "invalid bare request"},
                        )
                        return
                jid = format_job_id(0, state.next_seq)
                state.next_seq += 1
                default_po = "terminate" if runtime == "bare" else "move"
                rec: dict[str, object] = {
                    "job_id": jid,
                    "state": "pending",
                    "runtime": runtime,
                    "tier": payload.get("tier", "on-demand"),
                    "preemption_outcome": payload.get("preemption_outcome", default_po),
                }
                if payload.get("spec_digest"):
                    rec["spec_digest"] = payload["spec_digest"]
                state.sandboxes[jid] = rec
            self._send_json(201, rec)

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            auth = (self.headers.get("Authorization") or "").strip()
            is_admin = auth == f"Bearer {ADMIN_KEY}"
            with state.lock:
                if path == "/v1/sandboxes":
                    items = [
                        rec
                        for rec in state.sandboxes.values()
                        if is_admin or rec.get("runtime") != "bare"
                    ]
                    self._send_json(200, {"sandboxes": items})
                    return
                if path.startswith("/v1/sandboxes/"):
                    jid = path[len("/v1/sandboxes/") :]
                    rec = state.sandboxes.get(jid)
                    if rec is None or (not is_admin and rec.get("runtime") == "bare"):
                        self._send_json(404, {"error": "not_found", "message": "not found"})
                        return
                    self._send_json(200, rec)
                    return
            self._send_json(404, {"error": "not_found", "message": "not found"})

    return Handler


class BareRuntimeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.state = _BareApiState()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(self.state))
        host, port = self.server.server_address
        self.url = f"http://{host}:{port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)

    def test_sandbox_info_parses_runtime_json_and_kv(self) -> None:
        info = SandboxInfo.from_dict({"job_id": "job-0000000000000001", "state": "running", "runtime": "bare"})
        self.assertEqual(info.runtime, JobRuntime.BARE)
        self.assertEqual(info.to_dict()["runtime"], "bare")

        info_rv = SandboxInfo.from_dict({"job_id": "job-0000000000000002", "state": "pending", "runtime": "rvisor"})
        self.assertEqual(info_rv.runtime, JobRuntime.RVISOR)

        info_vivid = SandboxInfo.from_dict({"job_id": "job-000000000000000b", "state": "pending", "runtime": "vivid"})
        self.assertEqual(info_vivid.runtime, JobRuntime.VIVID)
        self.assertEqual(info_vivid.to_dict()["runtime"], "vivid")

        info_none = SandboxInfo.from_dict({"job_id": "job-0000000000000003", "state": "pending"})
        self.assertIsNone(info_none.runtime)
        self.assertNotIn("runtime", info_none.to_dict())

        info_null = SandboxInfo.from_dict({"job_id": "job-000000000000000y", "state": "pending", "runtime": None})
        self.assertIsNone(info_null.runtime)

        for bad_rt in ("", "vm", "docker", 123, True, [], {}):
            with self.assertRaises(ValueError, msg=f"expected ValueError for runtime={bad_rt!r}"):
                SandboxInfo.from_dict({"job_id": "job-0000000000000006", "state": "pending", "runtime": bad_rt})

        kv = SandboxInfo.from_kv_text("job_id=job-0000000000000004\nstate=pending\nruntime=bare\n")
        self.assertEqual(kv.runtime, JobRuntime.BARE)

        kv_vivid = SandboxInfo.from_kv_text("job_id=job-000000000000000c\nstate=pending\nruntime=vivid\n")
        self.assertEqual(kv_vivid.runtime, JobRuntime.VIVID)

        kv_none = SandboxInfo.from_kv_text("job_id=job-0000000000000005\nstate=pending\n")
        self.assertIsNone(kv_none.runtime)

    def test_client_validates_runtime_values(self) -> None:
        client = Client(self.url, api_key=ADMIN_KEY)
        for bad in ("vm", "", "docker", 123):
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                client.create_sandbox(runtime=bad)  # type: ignore[arg-type]

    def test_create_get_list_bare_and_rvisor_over_http(self) -> None:
        admin = Client(self.url, api_key=ADMIN_KEY)
        tenant = Client(self.url, api_key=TENANT_KEY)
        open_client = Client(self.url)

        # Tenant and open mode are refused with 403 forbidden_runtime.
        for c in (tenant, open_client):
            with self.assertRaises(ApiError) as ctx:
                c.create_sandbox(runtime="bare", spec_digest=SPEC_HEX)
            self.assertEqual(ctx.exception.status, 403)
            self.assertEqual(ctx.exception.code, "forbidden_runtime")

        # Admin creates bare job; preemption_outcome is omitted on the wire so server defaults to terminate.
        bare = admin.create_sandbox(runtime=JobRuntime.BARE, spec_digest=SPEC_HEX)
        self.assertEqual(bare.runtime, JobRuntime.BARE)
        self.assertEqual(bare.preemption_outcome, PreemptionOutcome.TERMINATE)
        self.assertEqual(self.state.last_create_payload["runtime"], "bare")  # type: ignore[index]
        self.assertNotIn("preemption_outcome", self.state.last_create_payload)  # type: ignore[arg-type]

        fetched = admin.get_sandbox(bare.job_id)
        self.assertEqual(fetched.runtime, JobRuntime.BARE)

        # Explicit preemption_outcome="move" is sent as-is and rejected by server (400).
        with self.assertRaises(ApiError) as ctx:
            admin.create_sandbox(
                runtime="bare",
                spec_digest=SPEC_HEX,
                preemption_outcome="move",
            )
        self.assertEqual(ctx.exception.status, 400)

        # High-level Sandbox.create supports runtime="bare" and exposes .runtime.
        sb = Sandbox.create(runtime="bare", spec_digest=SPEC_HEX, client=admin)
        self.assertEqual(sb.runtime, JobRuntime.BARE)

        # Tenant creates rvisor sandbox and does not see bare jobs in list.
        rv = tenant.create_sandbox(runtime="rvisor")
        self.assertEqual(rv.runtime, JobRuntime.RVISOR)
        tenant_list = tenant.list_sandboxes()
        self.assertEqual([s.job_id for s in tenant_list], [rv.job_id])
        self.assertEqual(tenant_list[0].runtime, JobRuntime.RVISOR)

        admin_list = admin.list_sandboxes()
        self.assertEqual(len(admin_list), 3)
        self.assertEqual(
            {s.runtime for s in admin_list},
            {JobRuntime.BARE, JobRuntime.RVISOR},
        )

    def test_bare_runtime_falls_back_from_rvrp_to_http(self) -> None:
        client = Client(self.url, api_key=ADMIN_KEY)
        fake_rpc = _FakeRpc()
        client._rpc = fake_rpc  # type: ignore[assignment]

        # runtime="bare" MUST bypass RVRP and use HTTP so runtime is not silently dropped.
        bare = client.create_sandbox(runtime="bare", spec_digest=SPEC_HEX)
        self.assertEqual(fake_rpc.calls, [])
        self.assertEqual(bare.runtime, JobRuntime.BARE)

        # Ordinary runtime="rvisor" still uses RVRP when configured.
        rv = client.create_sandbox(runtime="rvisor")
        self.assertEqual(fake_rpc.calls, ["create_sandbox"])
        self.assertEqual(rv.job_id, "job-0000000000000033")

    def test_job_runtime_exported_from_package_root(self) -> None:
        self.assertIs(rvisor.JobRuntime, JobRuntime)
        self.assertEqual(JobRuntime.RVISOR.value, "rvisor")
        self.assertEqual(JobRuntime.VIVID.value, "vivid")
        self.assertEqual(JobRuntime.BARE.value, "bare")
        self.assertFalse(hasattr(JobRuntime, "VM"))

    def test_vivid_runtime_create_payload_bypass_rvrp_and_reject_on_functions_workflows(self) -> None:
        client = Client(self.url, api_key=TENANT_KEY)
        fake_rpc = _FakeRpc()
        client._rpc = fake_rpc  # type: ignore[assignment]

        # runtime="vivid" and JobRuntime.VIVID serialize "runtime":"vivid" over HTTP and bypass RVRP.
        vv = client.create_sandbox(runtime="vivid")
        self.assertEqual(fake_rpc.calls, [])
        self.assertEqual(vv.runtime, JobRuntime.VIVID)
        self.assertEqual(self.state.last_create_payload["runtime"], "vivid")  # type: ignore[index]

        vv_enum = client.create_sandbox(runtime=JobRuntime.VIVID)
        self.assertEqual(fake_rpc.calls, [])
        self.assertEqual(vv_enum.runtime, JobRuntime.VIVID)
        self.assertEqual(self.state.last_create_payload["runtime"], "vivid")  # type: ignore[index]

        sb = Sandbox.create(runtime="vivid", client=client)
        self.assertEqual(sb.runtime, JobRuntime.VIVID)

        # Functions and workflows still refuse vivid (sandboxes only in this slice).
        for rt in ("vivid", JobRuntime.VIVID):
            with self.assertRaises(ValueError):
                client.create_function("fn-vivid", 10, image="img", runtime=rt)
            with self.assertRaises(ValueError):
                client.create_workflow("wf-vivid", runtime=rt)
            with self.assertRaises(ValueError):
                client.patch_workflow("wf-vivid", runtime=rt)


if __name__ == "__main__":
    unittest.main()
