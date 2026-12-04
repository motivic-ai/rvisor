"""`RVRP` v2 transport tests for the Python SDK.

The live cases run against a real `rvisor-infra-api --rpc-listen` process when the binary has been
built (`cargo build --bin rvisor-infra-api`), on ephemeral ports in a fresh temp directory.
"""

from __future__ import annotations

import os
import queue
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock

import rvisor
from rvisor import rpc
from rvisor.client import Client, generate_request_id, resolve_api_url
from rvisor.errors import (
    ApiError,
    ConfigurationError,
    NotFoundError,
    RvisorTimeoutError,
    TransportError,
    UnsupportedOperationError,
)
from rvisor.rvrpc_runtime import RvrpError, StatusCode
from rvisor.ids import format_worker_id
from rvisor.types import CreateMode, ExitReason, JobTier, PreemptionOutcome, SandboxInfo

_REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
_CRATE_PY = os.path.join(_REPO, "crates", "rvisor-rpc", "python")
_SDK_PY = os.path.join(_REPO, "python", "src", "rvisor")
_ADMIN = "rvk_py_rpc_test_admin"
_RPC_ENV = ("RVISOR_API_URL", "RVISOR_GATEWAY_URL", "RVISOR_PLATFORM_GATEWAY_URL", "RVISOR_RPC_URL")


def _api_bin() -> str | None:
    for profile in ("debug", "release"):
        path = os.path.join(_REPO, "target", profile, "rvisor-infra-api")
        if os.access(path, os.X_OK):
            return path
    return None


class VendoredRuntimeTest(unittest.TestCase):
    @unittest.skipUnless(os.path.isdir(_CRATE_PY), "not running from a repository checkout")
    def test_vendored_files_match_rvisor_rpc(self) -> None:
        for name in ("rvrpc_runtime.py", "rvisor_edge_rvrpc.py"):
            with open(os.path.join(_CRATE_PY, name), "rb") as a, open(
                os.path.join(_SDK_PY, name), "rb"
            ) as b:
                self.assertEqual(a.read(), b.read(), f"{name} drifted; re-copy from {_CRATE_PY}")


def restore_reply(*, worker_id: int, killed: bool = False) -> bytes:
    edge = rpc.edge
    record = edge.SandboxRecord(
        job_id="job-0000000000000007", state=edge.SandboxState.EXITED if killed else edge.SandboxState.RUNNING,
        tier=edge.JobTier.SPOT, preemption=edge.PreemptionOutcome.STOP,
        worker_id=worker_id, attempt=2, epoch=5, cpu_millis=1000, memory_mib=512,
        exit_code=137 if killed else 0, exit_count=int(killed), name="", last_snapshot=bytes(32),
        exit_reason=edge.SandboxExitReason.KILLED if killed else edge.SandboxExitReason.NONE,
    )
    return edge.RestoreSandboxResponse(deduplicated=killed, sandbox=record).encode()


class ConfigTest(unittest.TestCase):
    def setUp(self) -> None:
        patcher = mock.patch.dict(os.environ, {}, clear=False)
        patcher.start()
        self.addCleanup(patcher.stop)
        for key in _RPC_ENV + ("RVISOR_RPC_CA_CERT",):
            os.environ.pop(key, None)

    def test_url_parsing(self) -> None:
        self.assertEqual(rpc.parse_rpc_url("rvrp://127.0.0.1:7/"), ("127.0.0.1", 7, False))
        self.assertEqual(rpc.parse_rpc_url("rvrps://[::1]:9"), ("::1", 9, True))
        for bad in ("http://x:1", "rvrp://x", "rvrp://:1", "rvrp://x:0", "rvrp://x:1/p", "rvrp://u@x:1"):
            with self.assertRaises(ConfigurationError, msg=bad):
                rpc.parse_rpc_url(bad)
        self.assertTrue(rpc.is_rpc_url(" rvrps://h:1"))
        self.assertFalse(rpc.is_rpc_url("http://h:1"))

    def test_env_selection(self) -> None:
        os.environ["RVISOR_RPC_URL"] = "rvrp://127.0.0.1:9"
        only = Client()
        self.assertEqual((only.base_url, only.rpc_url), ("rvrp://127.0.0.1:9", "rvrp://127.0.0.1:9"))
        self.assertEqual(resolve_api_url(), "rvrp://127.0.0.1:9")
        with self.assertRaises(ConfigurationError):
            only.list_workflows()

        os.environ["RVISOR_API_URL"] = "http://127.0.0.1:8"
        both = Client()
        self.assertEqual((both.base_url, both.rpc_url), ("http://127.0.0.1:8", "rvrp://127.0.0.1:9"))

        from rvisor import sdk

        sdk.reset_default_client()
        self.addCleanup(sdk.reset_default_client)
        self.assertEqual(sdk._get_default_client().rpc_url, "rvrp://127.0.0.1:9")

        explicit = Client("http://127.0.0.1:7")
        self.assertIsNone(explicit.rpc_url)
        with self.assertRaises(ConfigurationError):
            explicit.ping()
        self.assertEqual(Client("http://h:1", rpc_url="rvrp://h:2").rpc_url, "rvrp://h:2")
        with self.assertRaises(ConfigurationError):
            Client("rvrps://h:2")

    def test_error_mapping(self) -> None:
        def m(code: StatusCode) -> Exception:
            return rpc.map_rpc_error(RvrpError(code, "boom"), "Get")

        self.assertIsInstance(m(StatusCode.NOT_FOUND), NotFoundError)
        self.assertEqual(m(StatusCode.NOT_FOUND).status, 404)
        self.assertIsInstance(m(StatusCode.UNIMPLEMENTED), UnsupportedOperationError)
        self.assertIsInstance(m(StatusCode.DEADLINE_EXCEEDED), RvisorTimeoutError)
        for code, status in (
            (StatusCode.UNAUTHENTICATED, 401),
            (StatusCode.PERMISSION_DENIED, 403),
            (StatusCode.FAILED_PRECONDITION, 409),
            (StatusCode.RESOURCE_EXHAUSTED, 429),
            (StatusCode.UNAVAILABLE, 503),
            (StatusCode.INTERNAL, 500),
        ):
            err = m(code)
            self.assertIsInstance(err, ApiError)
            self.assertEqual(err.status, status)
            self.assertIn("rvrp:Get", str(err))

    def test_a_stopped_record_is_resumable_and_an_exited_one_is_not(self) -> None:
        edge = rpc.edge

        def info(state: int, **over: object) -> SandboxInfo:
            fields: dict[str, object] = dict(
                job_id="job-0000000000000007", state=state, tier=edge.JobTier.ON_DEMAND,
                preemption=edge.PreemptionOutcome.MOVE, worker_id=0, attempt=0, epoch=0,
                cpu_millis=0, memory_mib=0, exit_code=0, exit_count=0, name="",
                last_snapshot=bytes(32), exit_reason=edge.SandboxExitReason.NONE,
            )
            fields.update(over)
            wire = edge.SandboxRecord(**fields).encode()
            return rpc._info_from_record(edge.SandboxRecord.decode(wire))

        stopped = info(edge.SandboxState.STOPPED, exit_count=1, last_snapshot=b"\xab" * 32)
        self.assertEqual((stopped.state, stopped.last_snapshot), ("stopped", "ab" * 32))
        self.assertEqual(stopped.exit.reason, ExitReason.MOVED)

        exited = info(edge.SandboxState.EXITED, exit_code=3, exit_count=1)
        self.assertEqual((exited.state, exited.last_snapshot), ("exited", None))
        self.assertEqual((exited.exit.reason, exited.exit.exit_code), (ExitReason.EXITED, 3))

        for reason in (ExitReason.KILLED, ExitReason.SIGNALED, ExitReason.FAILED,
                       ExitReason.MOVED, ExitReason.EXITED):
            record = info(edge.SandboxState.EXITED, exit_reason=edge.SandboxExitReason[reason.name])
            self.assertEqual(record.exit.reason, reason)

        running = info(edge.SandboxState.RUNNING, exit_count=2, last_snapshot=b"\xab" * 32)
        self.assertEqual((running.state, running.exit, running.last_snapshot), ("running", None, "ab" * 32))
        self.assertEqual((running.worker_id, running.attempt, running.epoch), (None, None, None))

        placed = info(edge.SandboxState.RUNNING, worker_id=0x1A2B, attempt=2, epoch=5)
        self.assertEqual((placed.worker_id, placed.attempt, placed.epoch), (format_worker_id(0x1A2B), 2, 5))

        batch = info(edge.SandboxState.PENDING, tier=edge.JobTier.BATCH)
        self.assertEqual(batch.tier, JobTier.BATCH)

    def test_resume_without_digest_sends_zero_over_rvrp(self) -> None:
        edge = rpc.edge
        with Client("rvrp://test:1") as client, mock.patch.object(
            rpc.RpcTransport, "_call", return_value=restore_reply(worker_id=7, killed=True)
        ) as call:
            job_id = "job-0000000000000007"
            info = client.resume_sandbox(job_id)
            self.assertEqual(info.job_id, job_id)
            self.assertEqual((info.tier, info.preemption_outcome), (JobTier.SPOT, PreemptionOutcome.STOP))
            self.assertEqual(info.exit.reason, ExitReason.KILLED)
        method, body, _ = call.call_args.args
        self.assertEqual(method, edge.METHOD_RESTORE_SANDBOX)
        req = edge.RestoreSandboxRequest.decode(body)
        self.assertEqual((req.tier, req.preemption), (edge.JobTier.ON_DEMAND, edge.PreemptionOutcome.MOVE))
        self.assertEqual((req.mode, req.job_id, req.manifest_digest), (edge.RestoreMode.RESUME, job_id, bytes(32)))

    def test_a_create_and_a_restore_name_the_worker_in_its_text_form(self) -> None:
        edge = rpc.edge
        transport = object.__new__(rpc.RpcTransport)
        asked = dict(
            request_id="00" * 16, tier=JobTier.ON_DEMAND, preemption_outcome=PreemptionOutcome.MOVE,
            cpu_millis=None, memory_mib=None, wait=None,
        )

        def answer(worker_id: int) -> bytes:
            return edge.CreateSandboxResponse(
                job_id="job-0000000000000007", state=edge.SandboxState.RUNNING, deduplicated=False,
                worker_id=worker_id, attempt=2, epoch=5,
            ).encode()

        for worker_id, placement in ((0x1A2B, (format_worker_id(0x1A2B), 2, 5)), (0, (None, None, None))):
            with mock.patch.object(rpc.RpcTransport, "_call", side_effect=[answer(worker_id), restore_reply(worker_id=worker_id)]):
                created = transport.create_sandbox(spec_digest=None, image_digest=None, **asked)
                cloned = transport.restore_sandbox(
                    manifest_digest="ab" * 32, mode=CreateMode.CLONE, job_id=None, **asked
                )
            for made in (created, cloned):
                self.assertEqual((made.worker_id, made.attempt, made.epoch), placement)
        self.assertRegex(format_worker_id(0x1A2B), r"^worker-[0-9a-z]{13}$")

    def test_connect_refused_is_transport_error(self) -> None:
        import socket

        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        s.close()
        with self.assertRaises(TransportError):
            Client(f"rvrp://127.0.0.1:{port}").get_sandbox("job-0000000000000001")

    def test_create_sandbox_with_image_bypasses_rvrp_and_never_drops_image(self) -> None:
        self.assertFalse(hasattr(Client, "stream_exec"))
        c = Client("http://127.0.0.1:1")
        self.addCleanup(c.close)
        fake_rpc = mock.Mock()
        c._rpc = fake_rpc
        seen: list[dict[str, object]] = []

        def fake_request(method: str, path: str, *, json_body=None, **kwargs):  # type: ignore[no-untyped-def]
            seen.append({"method": method, "path": path, "json_body": json_body})
            from rvisor.transport import RawHttpResponse

            return RawHttpResponse(
                status=201,
                reason="Created",
                headers={"content-type": "application/json"},
                body=b'{"job_id":"job-0000000000000001","state":"running","image":"ubuntu:24.04"}',
            )

        with mock.patch.object(c, "_request", side_effect=fake_request):
            info = c.create_sandbox(image="ubuntu:24.04")
        fake_rpc.create_sandbox.assert_not_called()
        self.assertEqual(info.job_id, "job-0000000000000001")
        self.assertEqual(len(seen), 1)
        self.assertEqual(seen[0]["json_body"]["image"], "ubuntu:24.04")  # type: ignore[index]

    def test_rpc_wait_defaults_true_matching_http(self) -> None:
        edge = rpc.edge
        transport = object.__new__(rpc.RpcTransport)
        reply = edge.CreateSandboxResponse(
            job_id="job-0000000000000007", state=edge.SandboxState.RUNNING, deduplicated=False,
            worker_id=0, attempt=1, epoch=1,
        ).encode()

        for wait_arg, expected_wire in ((None, True), (True, True), (False, False)):
            with mock.patch.object(rpc.RpcTransport, "_call", return_value=reply) as call:
                transport.create_sandbox(
                    request_id="00" * 16,
                    spec_digest=None,
                    image_digest=None,
                    tier=JobTier.ON_DEMAND,
                    preemption_outcome=PreemptionOutcome.MOVE,
                    cpu_millis=None,
                    memory_mib=None,
                    wait=wait_arg,
                )
            _, body, _ = call.call_args.args
            req = edge.CreateSandboxRequest.decode(body)
            self.assertEqual(req.wait, expected_wire)


def _stop(proc: subprocess.Popen) -> None:
    if proc.poll() is None:
        proc.kill()
    proc.wait(timeout=10)
    if proc.stdout is not None:
        proc.stdout.close()


def _start_api(state_dir: str, rpc_listen: str = "127.0.0.1:0") -> tuple[subprocess.Popen, str, str]:
    """Start `rvisor-infra-api`; returns `(proc, http_url, rpc_url)` and kills it on failure."""
    proc = subprocess.Popen(
        [
            _api_bin(),
            "--listen", "127.0.0.1:0",
            "--rpc-listen", rpc_listen,
            "--state-dir", state_dir,
            "--api-key", _ADMIN,
            "--ready-timeout-ms", "200",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        start_new_session=True,
    )
    try:
        lines: queue.Queue[str] = queue.Queue()

        def pump() -> None:
            for line in proc.stdout:
                lines.put(line)

        threading.Thread(target=pump, daemon=True).start()
        http = rpc_addr = None
        while http is None or rpc_addr is None:
            line = lines.get(timeout=15)
            if line.startswith("listening="):
                http = line.split("=", 1)[1].strip()
            elif line.startswith("rpc_listen="):
                rpc_addr = line.split("=", 1)[1].strip()
        return proc, f"http://{http}", f"rvrp://{rpc_addr}"
    except BaseException:
        _stop(proc)
        raise


@unittest.skipUnless(_api_bin(), "build rvisor-infra-api first (cargo build --bin rvisor-infra-api)")
class LiveApiTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp = tempfile.mkdtemp(prefix=f"rvisor-py-rpc-{os.getpid()}-")
        try:
            cls.proc, cls.http_url, cls.rpc_url = _start_api(os.path.join(cls.tmp, "state"))
        except BaseException:
            shutil.rmtree(cls.tmp, ignore_errors=True)
            raise

    @classmethod
    def tearDownClass(cls) -> None:
        _stop(cls.proc)
        shutil.rmtree(cls.tmp, ignore_errors=True)

    def client(self, **kw) -> Client:
        c = Client(self.http_url, api_key=kw.pop("api_key", _ADMIN), rpc_url=self.rpc_url, **kw)
        self.addCleanup(c.close)
        return c

    def test_lifecycle_over_rvrp(self) -> None:
        c = self.client()
        self.assertGreater(c.ping(), 0.0)
        req_id = generate_request_id()
        created = c.create_sandbox(
            idempotency_key=req_id,
            tier=JobTier.SPOT,
            preemption_outcome=PreemptionOutcome.STOP,
            wait=False,
        )
        self.assertEqual((created.state, created.tier), ("pending", JobTier.SPOT))
        self.assertEqual(c.create_sandbox(idempotency_key=req_id, wait=False).id, created.id)

        got = c.get_sandbox(created.id)
        self.assertEqual((got.id, got.preemption_outcome), (created.id, PreemptionOutcome.STOP))
        self.assertFalse(got.is_exited)
        http_only = Client(self.http_url, api_key=_ADMIN)
        self.addCleanup(http_only.close)
        self.assertEqual(http_only.get_sandbox(created.id).tier, JobTier.SPOT)
        other = http_only.create_sandbox(wait=False)
        ids = {s.id for s in c.list_sandboxes()}
        self.assertTrue({created.id, other.id} <= ids)

        with self.assertRaises(NotFoundError):
            c.get_sandbox("job-0000000000xsnjfz")
        with self.assertRaises(ApiError) as unplaced:
            c.terminate_sandbox(created.id, grace_ms=0)
        self.assertEqual(unplaced.exception.status, 409)

        chunks = c._require_rpc().stream_exec(created.id, stdin=b"hi")
        self.assertEqual([ch.data for ch in chunks], [b"hi"])
        self.assertEqual([ch.seq for ch in chunks], [0])

        with self.assertRaises(NotFoundError) as resume:
            c.resume_sandbox("job-0000000000xsnjfy", wait=False)
        self.assertIn("rvrp:RestoreSandbox", str(resume.exception))

        # Clone and resume WITH manifest_digest route over RVRP RestoreSandbox.
        with self.assertRaises(NotFoundError) as clone_err:
            c._require_rpc().restore_sandbox(
                request_id=generate_request_id(),
                manifest_digest="ab" * 32,
                mode=CreateMode.CLONE,
                job_id=None,
                tier=JobTier.SPOT,
                preemption_outcome=PreemptionOutcome.MOVE,
                cpu_millis=None,
                memory_mib=None,
                wait=False,
                name="py-clone",
            )
        self.assertIn("rvrp:RestoreSandbox", str(clone_err.exception))

        with self.assertRaises(NotFoundError) as resume_manifest_err:
            c._require_rpc().restore_sandbox(
                request_id=generate_request_id(),
                manifest_digest="ab" * 32,
                mode=CreateMode.RESUME,
                job_id="job-0000000000xsnjfx",
                tier=JobTier.ON_DEMAND,
                preemption_outcome=PreemptionOutcome.MOVE,
                cpu_millis=None,
                memory_mib=None,
                wait=False,
                name=None,
            )
        self.assertIn("rvrp:RestoreSandbox", str(resume_manifest_err.exception))

        # Snapshot with fork/stop routes over RVRP SnapshotSandbox.
        with self.assertRaises(ApiError) as snap_pending:
            c.snapshot_sandbox(created.id, mode="fork")
        self.assertEqual(snap_pending.exception.status, 409)
        self.assertIn("rvrp:SnapshotSandbox", str(snap_pending.exception))

        with self.assertRaises(NotFoundError) as snap_missing:
            c.snapshot_sandbox("job-0000000000xsnjfw", mode="stop")
        self.assertIn("rvrp:SnapshotSandbox", str(snap_missing.exception))

        # Snapshot with template falls back to HTTP (501) on dual client.
        with self.assertRaises(UnsupportedOperationError) as snap_tpl:
            c.snapshot_sandbox(created.id, mode="template")
        self.assertNotIn("rvrp:", str(snap_tpl.exception))

    def test_auth_and_rpc_only(self) -> None:
        with self.assertRaises(ApiError) as bad:
            self.client(api_key="wrong").get_sandbox("job-0000000000000001")
        self.assertEqual(bad.exception.status, 401)

        only = Client(self.rpc_url, api_key=_ADMIN)
        self.addCleanup(only.close)
        self.assertTrue(only.health().ok)
        sb = only.create_sandbox(wait=False)
        self.assertEqual(only.get_sandbox(sb.id).id, sb.id)
        with self.assertRaises(UnsupportedOperationError) as only_tpl:
            only.snapshot_sandbox(sb.id, mode="template")
        self.assertIn("rvrp:SnapshotSandbox", str(only_tpl.exception))

    def test_threads_share_one_connection(self) -> None:
        from concurrent.futures import ThreadPoolExecutor

        c = self.client()
        sb = c.create_sandbox(wait=False)
        with ThreadPoolExecutor(16) as pool:
            ids = list(pool.map(lambda _: c.get_sandbox(sb.id).id, range(256)))
        self.assertEqual(set(ids), {sb.id})

    def test_reconnects_after_the_api_restarts_on_the_same_port(self) -> None:
        tmp = tempfile.mkdtemp(prefix=f"rvisor-py-rpc-restart-{os.getpid()}-")
        self.addCleanup(shutil.rmtree, tmp, True)
        rpc_listen = "127.0.0.1:0"
        if sys.platform == "linux":
            # A bound, non-listening SO_REUSEADDR socket keeps the port out of the ephemeral pool
            # while the API rebinds it; elsewhere that needs SO_REUSEPORT, which the API does not set.
            hold = socket.socket()
            self.addCleanup(hold.close)
            hold.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            hold.bind(("127.0.0.1", 0))
            rpc_listen = "%s:%d" % hold.getsockname()
        proc, _, url = _start_api(os.path.join(tmp, "a"), rpc_listen)
        self.addCleanup(_stop, proc)
        rpc_listen = url.removeprefix("rvrp://")
        streamer, pinger = Client(url, api_key=_ADMIN), Client(url, api_key=_ADMIN)
        for c in (streamer, pinger):
            self.addCleanup(c.close)
        sb = streamer.create_sandbox(wait=False)
        self.assertEqual(len(streamer._require_rpc().stream_exec(sb.id, stdin=b"ping")), 1)
        self.assertGreater(pinger.ping(), 0.0)

        _stop(proc)
        proc, _, _ = _start_api(os.path.join(tmp, "b"), rpc_listen)
        self.addCleanup(_stop, proc)
        fresh = Client(url, api_key=_ADMIN)
        self.addCleanup(fresh.close)
        sb = fresh.create_sandbox(wait=False)
        self.assertEqual(len(streamer._require_rpc().stream_exec(sb.id, stdin=b"ping")), 1)
        self.assertGreater(pinger.ping(), 0.0)
        self.assertEqual(pinger.get_sandbox(sb.id).id, sb.id)


if __name__ == "__main__":
    unittest.main()
