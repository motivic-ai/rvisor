"""Unit, mock-HTTP, and live rvisor-infra-api tests for `/v1/workflows` and `/v1/internal/workflows`."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any

from rvisor import (
    ApiError,
    Client as PublicClient,
    NotFoundError,
    TransportError,
    Workflow,
)
from rvisor.admin import AdminClient, AdminClient as Client
from rvisor.compute import WorkflowRun, WorkflowRunStatus
from rvisor.types import JobRuntime, JobTier
from rvisor.workflows import (
    DeleteWorkflowResponse,
    MAX_DESCRIPTION_LEN,
    MAX_ENTRY_FUNCTION_LEN,
    MAX_IDEMPOTENCY_KEY_LEN,
    MAX_RUN_ID_LEN,
    MAX_STEP_ERROR_LEN,
    MAX_STEP_KEY_LEN,
    MAX_WORKFLOW_NAME_LEN,
    MAX_WORKFLOW_RETRIES,
    MAX_WORKFLOW_TIMEOUT_MS,
    WorkflowDefinition,
    WorkflowListResponse,
    WorkflowRunListResponse,
    WorkflowRunRecord,
    WorkflowRunRecordStatus,
    WorkflowStepCheckpointResponse,
    WorkflowStepRecord,
    WorkflowStepStatus,
    validate_description,
    validate_entry_function,
    validate_idempotency_key,
    validate_output_digest,
    validate_run_id,
    validate_step_error,
    validate_step_key,
    validate_workflow_name,
    validate_workflow_retries,
    validate_workflow_timeout_ms,
)
from rvisor.ids import format_job_id


class _MockApiServer:
    """Minimal local HTTP/1.1 mock server capturing requests on an ephemeral port."""

    def __init__(self, handler_fn: Any) -> None:
        self.requests: list[tuple[str, str, dict[str, str], dict[str, Any] | None]] = []
        server_ref = self

        class _Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def _handle(self) -> None:
                length = int(self.headers.get("Content-Length", "0") or "0")
                raw_body = self.rfile.read(length) if length > 0 else b""
                parsed_body = json.loads(raw_body.decode("utf-8")) if raw_body else None
                hdrs = {k.lower(): v for k, v in self.headers.items()}
                server_ref.requests.append((self.command, self.path, hdrs, parsed_body))
                status, payload = handler_fn(self.command, self.path, hdrs, parsed_body)
                data = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = _handle
            do_POST = _handle
            do_PATCH = _handle
            do_DELETE = _handle

        self._httpd = HTTPServer(("127.0.0.1", 0), _Handler)
        self.url = f"http://127.0.0.1:{self._httpd.server_port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


def _find_api_bin() -> Path | None:
    repo_root = Path(__file__).resolve().parents[2]
    for profile in ("debug", "release"):
        candidate = repo_root / "target" / profile / "rvisor-infra-api"
        if candidate.is_file():
            return candidate
    return None


class WorkflowsUnitTest(unittest.TestCase):
    def test_no_symbol_collision_with_compute_workflow_types(self) -> None:
        # compute.py exports Workflow, WorkflowRun, WorkflowRunStatus; workflows.py exports
        # WorkflowDefinition, WorkflowRunRecord, WorkflowRunRecordStatus without shadowing.
        self.assertIsNot(Workflow, WorkflowDefinition)
        self.assertIsNot(WorkflowRun, WorkflowRunRecord)
        self.assertIsNot(WorkflowRunStatus, WorkflowRunRecordStatus)

    def test_validators_and_enums(self) -> None:
        self.assertEqual(validate_workflow_name("a"), "a")
        self.assertEqual(
            validate_workflow_name("a" * MAX_WORKFLOW_NAME_LEN),
            "a" * MAX_WORKFLOW_NAME_LEN,
        )
        for bad in ("", "a" * (MAX_WORKFLOW_NAME_LEN + 1), "-bad", "bad-", "Upper", "a_b", "../x"):
            with self.assertRaises(ValueError):
                validate_workflow_name(bad)

        self.assertEqual(validate_step_key("step.1:init_ok-2"), "step.1:init_ok-2")
        for bad in ("", "k" * (MAX_STEP_KEY_LEN + 1), ".", "..", "a/b", "a?b"):
            with self.assertRaises(ValueError):
                validate_step_key(bad)

        self.assertEqual(validate_run_id("wfr-0000000000000001"), "wfr-0000000000000001")
        for bad in ("", "r" * (MAX_RUN_ID_LEN + 1), ".", "..", "a/b"):
            with self.assertRaises(ValueError):
                validate_run_id(bad)

        self.assertEqual(validate_idempotency_key("idem-1"), "idem-1")
        for bad in ("", "i" * (MAX_IDEMPOTENCY_KEY_LEN + 1), "has space", "bad\n"):
            with self.assertRaises(ValueError):
                validate_idempotency_key(bad)

        self.assertEqual(validate_entry_function("fn.entry:v1"), "fn.entry:v1")
        for bad in ("", "f" * (MAX_ENTRY_FUNCTION_LEN + 1), "bad/fn"):
            with self.assertRaises(ValueError):
                validate_entry_function(bad)

        self.assertEqual(validate_description("d" * MAX_DESCRIPTION_LEN), "d" * MAX_DESCRIPTION_LEN)
        with self.assertRaises(ValueError):
            validate_description("d" * (MAX_DESCRIPTION_LEN + 1))

        self.assertEqual(validate_step_error("e" * MAX_STEP_ERROR_LEN), "e" * MAX_STEP_ERROR_LEN)
        with self.assertRaises(ValueError):
            validate_step_error("e" * (MAX_STEP_ERROR_LEN + 1))

        self.assertEqual(validate_output_digest("a" * 64), "a" * 64)
        for bad in ("a" * 63, "g" * 64):
            with self.assertRaises(ValueError):
                validate_output_digest(bad)

        self.assertEqual(validate_workflow_retries(0), 0)
        self.assertEqual(validate_workflow_retries(MAX_WORKFLOW_RETRIES), MAX_WORKFLOW_RETRIES)
        with self.assertRaises(ValueError):
            validate_workflow_retries(MAX_WORKFLOW_RETRIES + 1)

        self.assertEqual(validate_workflow_timeout_ms(1), 1)
        self.assertEqual(
            validate_workflow_timeout_ms(MAX_WORKFLOW_TIMEOUT_MS), MAX_WORKFLOW_TIMEOUT_MS
        )
        with self.assertRaises(ValueError):
            validate_workflow_timeout_ms(0)
        with self.assertRaises(ValueError):
            validate_workflow_timeout_ms(MAX_WORKFLOW_TIMEOUT_MS + 1)

        self.assertFalse(WorkflowRunRecordStatus.RUNNING.is_terminal)
        self.assertTrue(WorkflowRunRecordStatus.SUCCEEDED.is_terminal)
        self.assertTrue(WorkflowRunRecordStatus.FAILED.is_terminal)
        self.assertTrue(WorkflowRunRecordStatus.CANCELLED.is_terminal)
        self.assertEqual(WorkflowStepStatus.coerce("succeeded"), WorkflowStepStatus.SUCCEEDED)

    def test_mock_patch_unset_vs_none_and_idempotency_header(self) -> None:
        wf_obj = {
            "tenant_id": 10,
            "name": "etl",
            "generation": 1,
            "description": "updated",
            "steps": ["s1"],
            "max_retries": 3,
            "timeout_ms": 60000,
            "enabled": True,
            "tier": "spot",
            "runtime": "rvisor",
            "created_at_unix_ms": 1,
            "updated_at_unix_ms": 2,
        }
        run_obj = {
            "run_id": "wfr-0000000000000001",
            "tenant_id": 10,
            "workflow_name": "etl",
            "workflow_generation": 1,
            "status": "running",
            "idempotency_key": "idem-9",
            "created_at_unix_ms": 3,
            "updated_at_unix_ms": 3,
            "steps": [],
        }

        def handler(
            method: str,
            path: str,
            headers: dict[str, str],
            body: dict[str, Any] | None,
        ) -> tuple[int, dict[str, Any]]:
            if (method, path) == ("PATCH", "/v1/workflows/etl"):
                return (200, wf_obj)
            if (method, path) == ("POST", "/v1/workflows/etl/runs"):
                return (201, run_obj)
            return (404, {"error": "not_found"})

        srv = _MockApiServer(handler)
        try:
            client = Client(srv.url, api_key="k")
            # PATCH: description omitted (_UNSET), entry_function explicitly None -> null
            res = client.patch_workflow("etl", entry_function=None, tier=JobTier.SPOT)
            self.assertEqual(res.name, "etl")
            self.assertIsNone(res.entry_function)

            # POST run with idempotency_key sets both body and Idempotency-Key header
            run = client.start_workflow_run("etl", idempotency_key="idem-9")
            self.assertEqual(run.run_id, "wfr-0000000000000001")

            # tenant_id=0 rejected before hitting network
            with self.assertRaises(ValueError):
                client.list_workflows(tenant_id=0)
            with self.assertRaises(ValueError):
                client.list_internal_workflows(tenant_id=0)
            client.close()

            self.assertEqual(len(srv.requests), 2)
            patch_method, patch_path, _, patch_body = srv.requests[0]
            self.assertEqual((patch_method, patch_path), ("PATCH", "/v1/workflows/etl"))
            self.assertIsNotNone(patch_body)
            assert patch_body is not None
            self.assertNotIn("description", patch_body)
            self.assertIn("entry_function", patch_body)
            self.assertIsNone(patch_body["entry_function"])

            run_method, run_path, run_hdrs, run_body = srv.requests[1]
            self.assertEqual((run_method, run_path), ("POST", "/v1/workflows/etl/runs"))
            self.assertEqual(run_hdrs.get("idempotency-key"), "idem-9")
            self.assertEqual((run_body or {}).get("idempotency_key"), "idem-9")
        finally:
            srv.close()

    def test_step_and_run_job_id_roundtrip(self) -> None:
        runner_job = format_job_id(1, 42)
        step_job = format_job_id(1, 99)

        step = WorkflowStepRecord(
            step_key="extract",
            attempt=1,
            status=WorkflowStepStatus.SUCCEEDED,
            updated_at_unix_ms=1005,
            output_digest="ab" * 32,
            job_id=step_job,
        )
        step_dict = step.to_dict()
        self.assertEqual(step_dict["job_id"], step_job)
        self.assertEqual(WorkflowStepRecord.from_dict(step_dict), step)

        step_no_job = WorkflowStepRecord(
            step_key="extract",
            attempt=1,
            status=WorkflowStepStatus.RUNNING,
            updated_at_unix_ms=1004,
        )
        step_no_job_dict = step_no_job.to_dict()
        self.assertNotIn("job_id", step_no_job_dict)
        self.assertEqual(WorkflowStepRecord.from_dict(step_no_job_dict), step_no_job)

        run = WorkflowRunRecord(
            run_id="wfr-0000000000000001",
            tenant_id=10,
            workflow_name="etl",
            workflow_generation=1,
            status=WorkflowRunRecordStatus.RUNNING,
            created_at_unix_ms=1000,
            updated_at_unix_ms=1010,
            runner_job_id=runner_job,
            runner_attempt=2,
            steps=(step,),
        )
        run_dict = run.to_dict()
        self.assertEqual(run_dict["runner_job_id"], runner_job)
        self.assertEqual(run_dict["runner_attempt"], 2)
        self.assertEqual(WorkflowRunRecord.from_dict(run_dict), run)

        unclaimed = WorkflowRunRecord(
            run_id="wfr-0000000000000002",
            tenant_id=10,
            workflow_name="etl",
            workflow_generation=1,
            status=WorkflowRunRecordStatus.RUNNING,
            created_at_unix_ms=1000,
            updated_at_unix_ms=1000,
        )
        unclaimed_dict = unclaimed.to_dict()
        self.assertNotIn("runner_job_id", unclaimed_dict)
        self.assertNotIn("runner_attempt", unclaimed_dict)
        parsed_unclaimed = WorkflowRunRecord.from_dict(unclaimed_dict)
        self.assertIsNone(parsed_unclaimed.runner_job_id)
        self.assertEqual(parsed_unclaimed.runner_attempt, 0)
        self.assertEqual(parsed_unclaimed, unclaimed)

        # Malformed server payloads raise TransportError.
        with self.assertRaises(TransportError):
            WorkflowStepRecord.from_dict({**step_dict, "job_id": "not-a-job-id"})
        with self.assertRaises(TransportError):
            WorkflowRunRecord.from_dict({**run_dict, "runner_job_id": "not-a-job-id"})
        with self.assertRaises(TransportError):
            WorkflowRunRecord.from_dict({**run_dict, "runner_attempt": True})

    def test_mock_claim_runner_and_step_job_id(self) -> None:
        runner_job = format_job_id(2, 100)
        step_job = format_job_id(2, 101)

        def handler(
            method: str,
            path: str,
            headers: dict[str, str],
            body: dict[str, Any] | None,
        ) -> tuple[int, dict[str, Any]]:
            if (method, path) == (
                "POST",
                "/internal/v1/workflows/etl/runs/wfr-0000000000000001/runner",
            ):
                if (body or {}).get("attempt") == 1:
                    return (
                        200,
                        {
                            "run_id": "wfr-0000000000000001",
                            "tenant_id": 10,
                            "workflow_name": "etl",
                            "workflow_generation": 1,
                            "status": "running",
                            "created_at_unix_ms": 1,
                            "updated_at_unix_ms": 2,
                            "runner_job_id": runner_job,
                            "runner_attempt": 1,
                            "steps": [],
                        },
                    )
                return (
                    409,
                    {"error": "runner_conflict", "message": "already claimed"},
                )
            if (method, path) == (
                "POST",
                "/internal/v1/workflows/etl/runs/wfr-0000000000000001/steps/extract",
            ):
                return (
                    200,
                    {
                        "run_id": "wfr-0000000000000001",
                        "tenant_id": 10,
                        "workflow_name": "etl",
                        "run_status": "running",
                        "step": {
                            "step_key": "extract",
                            "attempt": 1,
                            "status": "running",
                            "job_id": step_job,
                            "updated_at_unix_ms": 3,
                        },
                    },
                )
            return (404, {"error": "not_found"})

        srv = _MockApiServer(handler)
        try:
            client = Client(srv.url, api_key="k")
            # Client-side validation rejects invalid inputs before network I/O.
            with self.assertRaises(ValueError):
                client.claim_workflow_runner(
                    "../bad", "wfr-0000000000000001", job_id=runner_job, attempt=1
                )
            with self.assertRaises(ValueError):
                client.claim_workflow_runner("etl", "..", job_id=runner_job, attempt=1)
            with self.assertRaises(ValueError):
                client.claim_workflow_runner(
                    "etl", "wfr-0000000000000001", job_id="bad-job", attempt=1
                )
            with self.assertRaises(ValueError):
                client.claim_workflow_runner(
                    "etl", "wfr-0000000000000001", job_id=runner_job, attempt=0
                )
            with self.assertRaises(ValueError):
                client.claim_workflow_runner(
                    "etl", "wfr-0000000000000001", job_id=runner_job, attempt=True
                )
            with self.assertRaises(ValueError):
                client.claim_workflow_runner(
                    "etl", "wfr-0000000000000001", job_id=runner_job, attempt=1, tenant_id=0
                )
            with self.assertRaises(ValueError):
                client.record_workflow_step(
                    "etl",
                    "wfr-0000000000000001",
                    "extract",
                    status=WorkflowStepStatus.RUNNING,
                    job_id="bad-job",
                )
            self.assertEqual(len(srv.requests), 0)

            claimed = client.claim_workflow_runner(
                "etl", "wfr-0000000000000001", job_id=runner_job, attempt=1
            )
            self.assertEqual(claimed.runner_job_id, runner_job)
            self.assertEqual(claimed.runner_attempt, 1)

            with self.assertRaises(ApiError) as ctx:
                client.claim_workflow_runner(
                    "etl", "wfr-0000000000000001", job_id=runner_job, attempt=2
                )
            self.assertEqual(ctx.exception.status, 409)

            ckpt = client.record_workflow_step(
                "etl",
                "wfr-0000000000000001",
                "extract",
                status=WorkflowStepStatus.RUNNING,
                attempt=1,
                job_id=step_job,
            )
            self.assertEqual(ckpt.step.job_id, step_job)
            client.close()

            self.assertEqual(len(srv.requests), 3)
            self.assertEqual(
                srv.requests[0][3],
                {"job_id": runner_job, "attempt": 1},
            )
            self.assertEqual(
                srv.requests[2][3],
                {"status": "running", "attempt": 1, "job_id": step_job},
            )
        finally:
            srv.close()


class WorkflowsLiveApiTest(unittest.TestCase):
    def test_live_api_workflows_end_to_end(self) -> None:
        api_bin = _find_api_bin()
        if api_bin is None:
            if os.environ.get("RVISOR_REQUIRE_LIVE_API") == "1":
                self.fail(
                    "RVISOR_REQUIRE_LIVE_API=1 is set, but `rvisor-infra-api` is not built "
                    "(run `cargo build --bin rvisor-infra-api`)"
                )
            self.skipTest("build `rvisor-infra-api` first (cargo build --bin rvisor-infra-api)")

        admin_key = "rvk_py_workflows_admin"
        with tempfile.TemporaryDirectory(prefix="rvisor-py-wf-") as tmpdir:
            proc = subprocess.Popen(
                [
                    str(api_bin),
                    "--listen",
                    "127.0.0.1:0",
                    "--internal-listen",
                    "127.0.0.1:0",
                    "--state-dir",
                    str(Path(tmpdir) / "state"),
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
                listen_addr = None
                internal_addr = None
                for line in proc.stdout:
                    stripped = line.strip()
                    if stripped.startswith("listening="):
                        listen_addr = stripped.split("=", 1)[1]
                    elif stripped.startswith("internal_listen="):
                        internal_addr = stripped.split("=", 1)[1]
                    if listen_addr is not None and internal_addr is not None:
                        break
                self.assertIsNotNone(listen_addr, "rvisor-infra-api did not report listening=")
                self.assertIsNotNone(
                    internal_addr, "rvisor-infra-api did not report internal_listen="
                )
                base_url = f"http://{listen_addr}"
                internal_url = f"http://{internal_addr}"

                unauth = PublicClient(base_url)
                admin = AdminClient(base_url, internal_url=internal_url, api_key=admin_key)
                t1 = admin.create_tenant(11, name="py-wf-a", issue_key=True)
                t2 = admin.create_tenant(22, name="py-wf-b", issue_key=True)
                assert t1.api_key and t2.api_key
                client_a = PublicClient(base_url, api_key=t1.api_key)
                runner_a_client = AdminClient(
                    base_url, internal_url=internal_url, api_key=t1.api_key
                )
                client_b = PublicClient(base_url, api_key=t2.api_key)

                try:
                    # 1. Fail-closed 401 unauthenticated
                    with self.assertRaises(ApiError) as ctx:
                        unauth.list_workflows()
                    self.assertEqual(ctx.exception.status, 401)

                    # 2. Create, get, list, PATCH update + null clearing
                    wf = client_a.create_workflow(
                        "nightly-etl",
                        description="initial",
                        entry_function="etl-main",
                        steps=["extract", "load"],
                        max_retries=4,
                        timeout_ms=120_000,
                        tier=JobTier.SPOT,
                    )
                    self.assertEqual(wf.name, "nightly-etl")
                    self.assertEqual(wf.tier, JobTier.SPOT)
                    self.assertEqual(wf.runtime, JobRuntime.RVISOR)

                    got = client_a.get_workflow("nightly-etl")
                    self.assertEqual(got, wf)

                    listed = client_a.list_workflows()
                    self.assertEqual(listed.count, 1)

                    patched = client_a.patch_workflow(
                        "nightly-etl",
                        description="updated",
                        entry_function=None,
                        tier=JobTier.BATCH,
                        enabled=False,
                    )
                    self.assertEqual(patched.description, "updated")
                    self.assertIsNone(patched.entry_function)
                    self.assertEqual(patched.tier, JobTier.BATCH)
                    self.assertFalse(patched.enabled)

                    # Disabled workflow refuses run (409)
                    with self.assertRaises(ApiError) as ctx:
                        client_a.start_workflow_run("nightly-etl")
                    self.assertEqual(ctx.exception.status, 409)

                    client_a.patch_workflow("nightly-etl", enabled=True)

                    # 3. Start run with idempotency_key deduplication, runner claim & durable steps
                    run1 = client_a.start_workflow_run("nightly-etl", idempotency_key="py-idem-1")
                    self.assertIsNone(run1.runner_job_id)
                    self.assertEqual(run1.runner_attempt, 0)
                    run1_dup = client_a.start_workflow_run(
                        "nightly-etl", idempotency_key="py-idem-1"
                    )
                    self.assertEqual(run1.run_id, run1_dup.run_id)

                    runner_a = format_job_id(1, 3001)
                    runner_b = format_job_id(1, 3002)
                    step_job = format_job_id(1, 4001)

                    claimed_a1 = runner_a_client.claim_workflow_runner(
                        "nightly-etl", run1.run_id, job_id=runner_a, attempt=1
                    )
                    self.assertEqual(claimed_a1.runner_job_id, runner_a)
                    self.assertEqual(claimed_a1.runner_attempt, 1)

                    # Idempotent retry succeeds.
                    claimed_a1_retry = runner_a_client.claim_workflow_runner(
                        "nightly-etl", run1.run_id, job_id=runner_a, attempt=1
                    )
                    self.assertEqual(claimed_a1_retry.runner_job_id, runner_a)
                    self.assertEqual(claimed_a1_retry.runner_attempt, 1)

                    # Different runner at same attempt -> 409 runner_conflict.
                    with self.assertRaises(ApiError) as ctx:
                        runner_a_client.claim_workflow_runner(
                            "nightly-etl", run1.run_id, job_id=runner_b, attempt=1
                        )
                    self.assertEqual(ctx.exception.status, 409)

                    # Takeover at attempt 2 succeeds.
                    claimed_b2 = runner_a_client.claim_workflow_runner(
                        "nightly-etl", run1.run_id, job_id=runner_b, attempt=2
                    )
                    self.assertEqual(claimed_b2.runner_job_id, runner_b)
                    self.assertEqual(claimed_b2.runner_attempt, 2)

                    # Stale attempt 1 -> 409 stale_runner_attempt.
                    with self.assertRaises(ApiError) as ctx:
                        runner_a_client.claim_workflow_runner(
                            "nightly-etl", run1.run_id, job_id=runner_a, attempt=1
                        )
                    self.assertEqual(ctx.exception.status, 409)

                    digest = "0123456789abcdef" * 4
                    ckpt = runner_a_client.record_workflow_step(
                        "nightly-etl",
                        run1.run_id,
                        "extract",
                        status=WorkflowStepStatus.SUCCEEDED,
                        attempt=1,
                        output_digest=digest,
                        job_id=step_job,
                    )
                    self.assertEqual(ckpt.step.output_digest, digest)
                    self.assertEqual(ckpt.step.job_id, step_job)
                    self.assertEqual(ckpt.run_status, WorkflowRunRecordStatus.RUNNING)

                    fetched_run = client_a.get_workflow_run("nightly-etl", run1.run_id)
                    self.assertEqual(fetched_run.runner_job_id, runner_b)
                    self.assertEqual(fetched_run.steps[0].job_id, step_job)

                    done = runner_a_client.record_workflow_step(
                        "nightly-etl",
                        run1.run_id,
                        "load",
                        status=WorkflowStepStatus.SUCCEEDED,
                        attempt=1,
                        complete_run=WorkflowRunRecordStatus.SUCCEEDED,
                    )
                    self.assertEqual(done.run_status, WorkflowRunRecordStatus.SUCCEEDED)

                    # Terminal run refuses further runner claims (409).
                    with self.assertRaises(ApiError) as ctx:
                        runner_a_client.claim_workflow_runner(
                            "nightly-etl", run1.run_id, job_id=runner_b, attempt=3
                        )
                    self.assertEqual(ctx.exception.status, 409)

                    # 4. Tenant isolation & admin /internal/v1/workflows
                    with self.assertRaises(NotFoundError):
                        client_b.get_workflow("nightly-etl")
                    with self.assertRaises(ApiError) as ctx:
                        client_b.list_workflows(tenant_id=11)
                    self.assertEqual(ctx.exception.status, 403)
                    with self.assertRaises(ApiError) as ctx:
                        client_b.create_workflow("bare-try", runtime=JobRuntime.BARE)
                    self.assertEqual(ctx.exception.status, 403)
                    with self.assertRaises(ApiError) as ctx:
                        runner_a_client.list_internal_workflows()
                    self.assertEqual(ctx.exception.status, 403)

                    ops = admin.create_workflow(
                        "ops-wf", tenant_id=22, runtime=JobRuntime.BARE, tier=JobTier.ON_DEMAND
                    )
                    self.assertEqual(ops.runtime, JobRuntime.BARE)
                    internal_all = admin.list_internal_workflows()
                    self.assertEqual(internal_all.count, 2)
                    internal_b = admin.list_internal_workflows(tenant_id=22)
                    self.assertEqual(internal_b.count, 1)
                    self.assertEqual(internal_b.workflows[0].name, "ops-wf")

                    # 5. Delete cancels active runs while preserving historical runs
                    run2 = client_a.start_workflow_run("nightly-etl")
                    del_resp = client_a.delete_workflow("nightly-etl")
                    self.assertTrue(del_resp.deleted)
                    self.assertEqual(del_resp.id, wf.id)

                    hist = client_a.get_workflow_run("nightly-etl", run2.run_id)
                    self.assertEqual(hist.status, WorkflowRunRecordStatus.CANCELLED)

                    with self.assertRaises(ApiError) as ctx:
                        runner_a_client.record_workflow_step(
                            "nightly-etl",
                            run2.run_id,
                            "extract",
                            status=WorkflowStepStatus.RUNNING,
                        )
                    self.assertEqual(ctx.exception.status, 409)
                finally:
                    unauth.close()
                    admin.close()
                    client_a.close()
                    runner_a_client.close()
                    client_b.close()
            finally:
                if proc.stdout is not None:
                    proc.stdout.close()
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)


if __name__ == "__main__":
    unittest.main()
