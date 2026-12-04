"""End-to-end tests for deployed Workflow runs: runner as a Function replica, steps on their own
Function replicas, surviving submitter exit, step retry without re-running committed steps, and
runner takeover replay."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import pickle
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from urllib.parse import urlparse

import rvisor
from rvisor import (
    Client,
    DataClient,
    Dict,
    Future,
    Queue,
    workflow_runner,
)
from rvisor.workflow_deploy import DeployedWorkflow, WorkflowRunError, deploy_workflow
from rvisor.workflows import WorkflowRunRecordStatus, WorkflowStepStatus

from test_data import _MockRvdtServer

TENANT = 7
NAMESPACE = f"tenant-{TENANT}"
SDK_ROOT = str(Path(rvisor.__file__).resolve().parents[1])

WORKFLOW_MODULE = '''
import rvisor
from rvisor.workflow_runner import current_workflow_run_id, workflow_step

NAMESPACE = "tenant-7"


def step_double(x, run_id):
    counts = rvisor.Dict("wf-step1-counts", namespace=NAMESPACE, codec="bytes")
    raw = counts.get(run_id)
    n = int(raw.decode("ascii")) + 1 if raw is not None else 1
    counts.put(run_id, str(n).encode("ascii"))
    return x * 2


def step_add_ten_flaky(x, run_id):
    marker = rvisor.Dict("wf-step2-flaky", namespace=NAMESPACE, codec="bytes")
    if marker.get(run_id) is None:
        marker.put(run_id, b"1")
        raise RuntimeError("forced transient step2 failure on attempt 1")
    return x + 10


def step_always_fail(x):
    raise RuntimeError(f"permanent failure on {x}")


def two_step_pipeline(x):
    run_id = current_workflow_run_id()
    doubled = workflow_step("double", x, run_id)
    return workflow_step("add-ten", doubled, run_id)


def failing_pipeline(x):
    return workflow_step("boom", x, max_retries=1)


if __name__ == "__main__":
    raise SystemExit("module main must not run in replicas")
'''


class _MockWorkflowApiServer:
    """Thread-safe in-process HTTP mock implementing the `/v1/functions` and `/v1/workflows`
    routes exercised by deployed Workflows (including runner claims and step checkpoints)."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.functions: dict[str, dict] = {}
        self.workflows: dict[str, dict] = {}
        self.runs: dict[tuple[str, str], dict] = {}
        self.run_seq = 0

        server_ref = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format, *args):  # noqa: A002
                pass

            def _read_json(self) -> dict:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length else b""
                return json.loads(raw.decode("utf-8")) if raw else {}

            def _send(self, status: int, body: dict) -> None:
                data = json.dumps(body).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self) -> None:  # noqa: N802
                path = urlparse(self.path).path
                with server_ref._lock:
                    if path == "/v1/frontend/quotas":
                        self._send(
                            200,
                            {
                                "quotas": [
                                    {
                                        "tenant_id": TENANT,
                                        "max_sandboxes": 100,
                                        "active_sandboxes": 0,
                                        "max_cpu_millis": 100_000,
                                        "active_cpu_millis": 0,
                                        "max_memory_mib": 100_000,
                                        "active_memory_mib": 0,
                                    }
                                ]
                            },
                        )
                        return
                    if path.startswith("/v1/functions/"):
                        name = path.removeprefix("/v1/functions/")
                        fn = server_ref.functions.get(name)
                        if fn is None:
                            self._send(404, {"code": "not_found", "message": f"function `{name}` not found"})
                            return
                        self._send(200, fn)
                        return
                    if path.startswith("/v1/workflows/"):
                        rest = path.removeprefix("/v1/workflows/").split("/")
                        if len(rest) == 1:
                            wf = server_ref.workflows.get(rest[0])
                            if wf is None:
                                self._send(404, {"code": "not_found", "message": "workflow not found"})
                                return
                            self._send(200, wf)
                            return
                        if len(rest) == 3 and rest[1] == "runs":
                            run = server_ref.runs.get((rest[0], rest[2]))
                            if run is None:
                                self._send(404, {"code": "not_found", "message": "run not found"})
                                return
                            self._send(200, server_ref._serialize_run(run))
                            return
                    self._send(404, {"code": "not_found", "message": f"unknown GET {path}"})

            def do_POST(self) -> None:  # noqa: N802
                path = urlparse(self.path).path
                body = self._read_json()
                now_ms = int(time.time() * 1000)
                with server_ref._lock:
                    if path == "/v1/functions":
                        name = body["name"]
                        rec = {
                            "tenant_id": TENANT,
                            "name": name,
                            "revision": 1,
                            "next_revision": 2,
                            "revisions": [],
                            "active_revision": 1,
                            "image": body.get("image"),
                            "spec_digest": "a" * 64,
                            "queue_object_id": int(body["queue_object_id"]),
                            "shape_class": 0,
                            "min_replicas": int(body.get("min_replicas", 0)),
                            "max_replicas": int(body.get("max_replicas", 4)),
                            "buffer_replicas": 0,
                            "cpu_millis": int(body.get("cpu_millis", 500)),
                            "memory_mib": int(body.get("memory_mib", 256)),
                            "target_concurrency": 1,
                            "max_concurrency": int(body.get("max_concurrency", 1)),
                            "scaleup_window_ms": 5000,
                            "scaledown_window_ms": 30000,
                            "stale_after_ms": 60000,
                            "tier": body.get("tier", "on-demand"),
                            "runtime": body.get("runtime", "rvisor"),
                            "created_at_unix_ms": now_ms,
                            "updated_at_unix_ms": now_ms,
                            "argv": body.get("argv", []),
                            "env": body.get("env", {}),
                        }
                        server_ref.functions[name] = rec
                        self._send(201, rec)
                        return
                    if path.startswith("/v1/functions/") and path.endswith("/admissions"):
                        name = path.removeprefix("/v1/functions/").removesuffix("/admissions")
                        fn = server_ref.functions.get(name)
                        if fn is None:
                            self._send(404, {"code": "not_found", "message": f"function `{name}` not found"})
                            return
                        self._send(
                            200,
                            {
                                "revision": fn["revision"],
                                "queue_object_id": fn["queue_object_id"],
                                "ready_replicas": 1,
                                "starting_replicas": 0,
                                "valid_for_ms": 60_000,
                            },
                        )
                        return
                    if path == "/v1/workflows":
                        name = body["name"]
                        wf = {
                            "tenant_id": TENANT,
                            "name": name,
                            "generation": 1,
                            "description": body.get("description"),
                            "entry_function": body.get("entry_function"),
                            "steps": list(body.get("steps", [])),
                            "max_retries": int(body.get("max_retries", 3)),
                            "timeout_ms": int(body.get("timeout_ms", 300_000)),
                            "enabled": bool(body.get("enabled", True)),
                            "tier": body.get("tier", "on-demand"),
                            "runtime": body.get("runtime", "rvisor"),
                            "created_at_unix_ms": now_ms,
                            "updated_at_unix_ms": now_ms,
                        }
                        server_ref.workflows[name] = wf
                        self._send(201, wf)
                        return
                    if path.startswith("/v1/workflows/"):
                        rest = path.removeprefix("/v1/workflows/").split("/")
                        wf_name = rest[0]
                        if len(rest) == 2 and rest[1] == "runs":
                            wf = server_ref.workflows.get(wf_name)
                            if wf is None:
                                self._send(404, {"code": "not_found", "message": "workflow not found"})
                                return
                            server_ref.run_seq += 1
                            run_id = f"run-{server_ref.run_seq:04d}"
                            run = {
                                "run_id": run_id,
                                "tenant_id": TENANT,
                                "workflow_name": wf_name,
                                "workflow_generation": wf["generation"],
                                "status": "running",
                                "idempotency_key": body.get("idempotency_key"),
                                "created_at_unix_ms": now_ms,
                                "updated_at_unix_ms": now_ms,
                                "completed_at_unix_ms": None,
                                "runner_job_id": None,
                                "runner_attempt": 0,
                                "steps": {},
                            }
                            server_ref.runs[(wf_name, run_id)] = run
                            self._send(201, server_ref._serialize_run(run))
                            return
                        if len(rest) == 4 and rest[1] == "runs" and rest[3] == "runner":
                            run = server_ref.runs.get((wf_name, rest[2]))
                            if run is None:
                                self._send(404, {"code": "not_found", "message": "run not found"})
                                return
                            if run["status"] != "running":
                                self._send(409, {"code": "run_terminal", "message": "run is terminal"})
                                return
                            attempt = int(body["attempt"])
                            job_id = str(body["job_id"])
                            cur_att = run["runner_attempt"]
                            if attempt < cur_att:
                                self._send(409, {"code": "stale_runner_attempt", "message": "stale attempt"})
                                return
                            if attempt == cur_att:
                                if run["runner_job_id"] != job_id:
                                    self._send(409, {"code": "runner_conflict", "message": "runner conflict"})
                                    return
                                self._send(200, server_ref._serialize_run(run))
                                return
                            run["runner_job_id"] = job_id
                            run["runner_attempt"] = attempt
                            run["updated_at_unix_ms"] = now_ms
                            self._send(200, server_ref._serialize_run(run))
                            return
                        if len(rest) == 5 and rest[1] == "runs" and rest[3] == "steps":
                            run = server_ref.runs.get((wf_name, rest[2]))
                            if run is None:
                                self._send(404, {"code": "not_found", "message": "run not found"})
                                return
                            if run["status"] != "running":
                                self._send(409, {"code": "run_terminal", "message": "run is terminal"})
                                return
                            step_key = rest[4]
                            existing = run["steps"].get(step_key)
                            target_attempt = int(body.get("attempt") or (existing["attempt"] if existing else 1))
                            if existing is not None:
                                if target_attempt < existing["attempt"]:
                                    self._send(409, {"code": "stale_step_attempt", "message": "stale step"})
                                    return
                                if target_attempt == existing["attempt"]:
                                    same = (
                                        body["status"] == existing["status"]
                                        and body.get("output_digest") == existing["output_digest"]
                                        and body.get("error") == existing["error"]
                                    )
                                    if not same:
                                        existing["status"] = body["status"]
                                        existing["output_digest"] = body.get("output_digest")
                                        existing["error"] = body.get("error")
                                        existing["job_id"] = body.get("job_id") or existing["job_id"]
                                        existing["updated_at_unix_ms"] = now_ms
                                    step_rec = existing
                                else:
                                    step_rec = {
                                        "step_key": step_key,
                                        "attempt": target_attempt,
                                        "status": body["status"],
                                        "output_digest": body.get("output_digest"),
                                        "error": body.get("error"),
                                        "job_id": body.get("job_id"),
                                        "updated_at_unix_ms": now_ms,
                                    }
                                    run["steps"][step_key] = step_rec
                            else:
                                step_rec = {
                                    "step_key": step_key,
                                    "attempt": target_attempt,
                                    "status": body["status"],
                                    "output_digest": body.get("output_digest"),
                                    "error": body.get("error"),
                                    "job_id": body.get("job_id"),
                                    "updated_at_unix_ms": now_ms,
                                }
                                run["steps"][step_key] = step_rec
                            if body.get("complete_run"):
                                run["status"] = body["complete_run"]
                                run["completed_at_unix_ms"] = now_ms
                            run["updated_at_unix_ms"] = now_ms
                            self._send(
                                200,
                                {
                                    "run_id": run["run_id"],
                                    "tenant_id": TENANT,
                                    "workflow_name": wf_name,
                                    "run_status": run["status"],
                                    "completed_at_unix_ms": run["completed_at_unix_ms"],
                                    "step": step_rec,
                                },
                            )
                            return
                    self._send(404, {"code": "not_found", "message": f"unknown POST {path}"})

            def do_PATCH(self) -> None:  # noqa: N802
                path = urlparse(self.path).path
                body = self._read_json()
                now_ms = int(time.time() * 1000)
                with server_ref._lock:
                    if path.startswith("/v1/functions/"):
                        name = path.removeprefix("/v1/functions/")
                        fn = server_ref.functions.get(name)
                        if fn is None:
                            self._send(404, {"code": "not_found", "message": "function not found"})
                            return
                        fn["revision"] += 1
                        fn["next_revision"] = fn["revision"] + 1
                        fn["active_revision"] = fn["revision"]
                        for k in ("queue_object_id", "argv", "env"):
                            if k in body:
                                fn[k] = body[k]
                        fn["updated_at_unix_ms"] = now_ms
                        self._send(200, fn)
                        return
                    if path.startswith("/v1/workflows/"):
                        name = path.removeprefix("/v1/workflows/")
                        wf = server_ref.workflows.get(name)
                        if wf is None:
                            self._send(404, {"code": "not_found", "message": "workflow not found"})
                            return
                        wf["generation"] += 1
                        for k in ("entry_function", "steps", "max_retries"):
                            if k in body:
                                wf[k] = body[k]
                        wf["updated_at_unix_ms"] = now_ms
                        self._send(200, wf)
                        return
                    self._send(404, {"code": "not_found", "message": f"unknown PATCH {path}"})

        self._httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self._httpd.server_port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()

    @staticmethod
    def _serialize_run(run: dict) -> dict:
        out = dict(run)
        out["steps"] = list(run["steps"].values())
        return out

    def close(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5.0)


class DeployedWorkflowTests(unittest.TestCase):
    def setUp(self) -> None:
        self.api_srv = _MockWorkflowApiServer()
        self.addCleanup(self.api_srv.close)
        self.data_srv = _MockRvdtServer()
        self.addCleanup(self.data_srv.close)
        self.client = Client(self.api_srv.url)
        self.addCleanup(self.client.close)
        self.data = DataClient(self.data_srv.url)
        self.addCleanup(self.data.close)
        self.tmp = Path(tempfile.mkdtemp(prefix="rvisor-wf-deploy-"))
        self.addCleanup(lambda: shutil.rmtree(self.tmp, ignore_errors=True))
        self.mod_path = self.tmp / "wf_app.py"
        self.mod_path.write_text(WORKFLOW_MODULE, encoding="utf-8")

    def _spawn_replica(self, fn_name: str, *, job_id: str) -> subprocess.Popen:
        fn = self.api_srv.functions[fn_name]
        env = {k: v for k, v in os.environ.items() if not k.startswith("RVISOR_")}
        env.update(fn["env"])
        env.update(
            RVISOR_DATA_URL=self.data_srv.url,
            RVISOR_REPLICA_JOB_ID=job_id,
            PYTHONDONTWRITEBYTECODE="1",
            PYTHONPATH=SDK_ROOT,
        )
        argv = [sys.executable, *fn["argv"][1:]]
        proc = subprocess.Popen(argv, env=env, cwd=self.tmp, stderr=subprocess.PIPE, text=True)

        def reap() -> None:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
            if proc.stderr is not None:
                proc.stderr.close()

        self.addCleanup(reap)
        return proc

    def test_two_step_workflow_survives_submitter_exit_and_retries_step_two(self) -> None:
        # Process A: deploy two-step workflow, start a run, print run_id, and EXIT before any
        # replica has even started.
        submitter_code = f"""
import importlib.util, json, sys
from rvisor.workflow_deploy import DeployedWorkflow, deploy_workflow

spec = importlib.util.spec_from_file_location("wf_app", {str(self.mod_path)!r})
mod = importlib.util.module_from_spec(spec)
sys.modules["wf_app"] = mod
spec.loader.exec_module(mod)

deploy_workflow(
    mod.two_step_pipeline,
    steps={{"double": mod.step_double, "add-ten": mod.step_add_ten_flaky}},
    name="two-step-wf",
    image="ubuntu",
    python=sys.executable,
    max_retries=2,
)
run = DeployedWorkflow("two-step-wf").start(21)
print(json.dumps({{"run_id": run.run_id}}))
"""
        base_env = {
            **{k: v for k, v in os.environ.items() if not k.startswith("RVISOR_")},
            "RVISOR_API_URL": self.api_srv.url,
            "RVISOR_DATA_URL": self.data_srv.url,
            "PYTHONPATH": SDK_ROOT,
            "PYTHONDONTWRITEBYTECODE": "1",
        }
        proc_a = subprocess.run(
            [sys.executable, "-c", submitter_code],
            env=base_env,
            capture_output=True,
            text=True,
            timeout=30.0,
            check=False,
        )
        self.assertEqual(proc_a.returncode, 0, msg=proc_a.stderr)
        run_id = json.loads(proc_a.stdout)["run_id"]

        # Submitter has exited; now start the runner replica and both step replicas.
        runner_job = "job-000000000000000a"
        step1_job = "job-000000000000000b"
        step2_job = "job-000000000000000c"
        self._spawn_replica("two-step-wf-runner", job_id=runner_job)
        self._spawn_replica("two-step-wf-s-double", job_id=step1_job)
        self._spawn_replica("two-step-wf-s-add-ten", job_id=step2_job)

        # Process B: brand-new process with only workflow name and run_id waits for verified output.
        reader_code = f"""
import json
from rvisor.workflow_deploy import DeployedWorkflow
res = DeployedWorkflow("two-step-wf").get_run({run_id!r}).wait(timeout=30.0)
print(json.dumps({{
    "value": res.value,
    "status": res.record.status.value,
    "runner_job_id": res.record.runner_job_id,
    "runner_attempt": res.record.runner_attempt,
    "steps": [
        {{"step_key": s.step_key, "attempt": s.attempt, "status": s.status.value, "job_id": s.job_id, "output_digest": s.output_digest}}
        for s in res.record.steps
    ],
    "journal": res.journal,
}}))
"""
        proc_b = subprocess.run(
            [sys.executable, "-c", reader_code],
            env=base_env,
            capture_output=True,
            text=True,
            timeout=40.0,
            check=False,
        )
        self.assertEqual(proc_b.returncode, 0, msg=proc_b.stderr)
        out = json.loads(proc_b.stdout)

        self.assertEqual(out["value"], 52)
        self.assertEqual(out["status"], "succeeded")
        self.assertEqual(out["runner_job_id"], runner_job)
        self.assertEqual(out["runner_attempt"], 1)

        steps_by_key = {s["step_key"]: s for s in out["steps"]}
        self.assertEqual(steps_by_key["double"]["attempt"], 1)
        self.assertEqual(steps_by_key["double"]["status"], "succeeded")
        self.assertEqual(steps_by_key["double"]["job_id"], step1_job)
        self.assertEqual(steps_by_key["add-ten"]["attempt"], 2)
        self.assertEqual(steps_by_key["add-ten"]["status"], "succeeded")
        self.assertEqual(steps_by_key["add-ten"]["job_id"], step2_job)

        # Journal proves step1 committed once and was NOT re-run across step2's retry.
        journal = out["journal"]
        self.assertEqual(len(journal), 3)
        self.assertEqual((journal[0]["step_key"], journal[0]["attempt"], journal[0]["status"], journal[0]["job_id"]), ("double", 1, "succeeded", step1_job))
        self.assertEqual((journal[1]["step_key"], journal[1]["attempt"], journal[1]["status"], journal[1]["job_id"]), ("add-ten", 1, "failed", step2_job))
        self.assertEqual((journal[2]["step_key"], journal[2]["attempt"], journal[2]["status"], journal[2]["job_id"]), ("add-ten", 2, "succeeded", step2_job))

        # Independent side-effect check inside step1's own replica proves step1 ran literally once.
        step1_count = Dict("wf-step1-counts", namespace=NAMESPACE, codec="bytes", data_client=self.data).get(run_id)
        self.assertEqual(step1_count, b"1")

    def test_runner_takeover_replays_committed_step_without_rerunning_it(self) -> None:
        spec = importlib.util.spec_from_file_location("wf_app", self.mod_path)
        mod = importlib.util.module_from_spec(spec)
        sys.modules["wf_app"] = mod
        self.addCleanup(sys.modules.pop, "wf_app", None)
        spec.loader.exec_module(mod)

        deploy_workflow(
            mod.two_step_pipeline,
            steps={"double": mod.step_double, "add-ten": mod.step_add_ten_flaky},
            name="takeover-wf",
            image="ubuntu",
            python=sys.executable,
            client=self.client,
            data_client=self.data,
        )
        step1_job = "job-0000000000000011"
        step2_job = "job-0000000000000012"
        self._spawn_replica("takeover-wf-s-double", job_id=step1_job)
        self._spawn_replica("takeover-wf-s-add-ten", job_id=step2_job)

        run_handle = DeployedWorkflow("takeover-wf", client=self.client, data_client=self.data).start(5)
        runner_env = self.api_srv.functions["takeover-wf-runner"]["env"]
        q_name = runner_env[workflow_runner.ENV_WORKFLOW_QUEUE]
        queue = Queue(q_name, namespace=NAMESPACE, codec="bytes", data_client=self.data)
        msg = queue.get(timeout=5.0, visibility_timeout=1.0)
        self.assertIsNotNone(msg)
        steps_map = json.loads(runner_env[workflow_runner.ENV_WORKFLOW_STEPS])

        # Runner 1 claims attempt 1, executes only step 1, then crashes before acking!
        runner1_job = "job-0000000000000001"
        rvisor.admin.AdminClient.claim_workflow_runner(
            self.client, "takeover-wf", run_handle.run_id, job_id=runner1_job, attempt=1  # type: ignore[arg-type]
        )
        ctx1 = workflow_runner._DeployedWorkflowContext(
            workflow_name="takeover-wf",
            run_id=run_handle.run_id,
            steps_map=steps_map,
            namespace=NAMESPACE,
            tenant_id=None,
            default_max_retries=2,
            deadline_monotonic=time.monotonic() + 30.0,
            api_client=self.client,
            data_client=self.data,
        )
        self.assertEqual(ctx1.run_step("double", 5, run_handle.run_id), 10)
        msg.nack()  # simulate lost runner -> redelivered with attempts=2

        # Runner 2 takes over with attempt=2 and completes the full pipeline.
        runner2_job = "job-0000000000000002"
        self._spawn_replica("takeover-wf-runner", job_id=runner2_job)
        res = run_handle.wait(timeout=30.0)
        self.assertEqual(res.value, 20)
        self.assertEqual(res.record.status, WorkflowRunRecordStatus.SUCCEEDED)
        self.assertEqual(res.record.runner_job_id, runner2_job)
        self.assertEqual(res.record.runner_attempt, 2)
        # step1 ran ONCE (under runner 1) and was replayed from durable Dict by runner 2.
        step1_count = Dict("wf-step1-counts", namespace=NAMESPACE, codec="bytes", data_client=self.data).get(
            run_handle.run_id
        )
        self.assertEqual(step1_count, b"1")
        steps_by_key = {s.step_key: s for s in res.record.steps}
        self.assertEqual(steps_by_key["double"].job_id, step1_job)
        self.assertEqual(steps_by_key["add-ten"].attempt, 2)
        self.assertEqual(steps_by_key["add-ten"].job_id, step2_job)

    def test_exhausted_step_retries_marks_run_failed_and_raises_workflow_run_error(self) -> None:
        spec = importlib.util.spec_from_file_location("wf_app", self.mod_path)
        mod = importlib.util.module_from_spec(spec)
        sys.modules["wf_app"] = mod
        self.addCleanup(sys.modules.pop, "wf_app", None)
        spec.loader.exec_module(mod)

        deploy_workflow(
            mod.failing_pipeline,
            steps={"boom": mod.step_always_fail},
            name="fail-wf",
            image="ubuntu",
            python=sys.executable,
            max_retries=1,
            client=self.client,
            data_client=self.data,
        )
        runner_job = "job-000000000000002a"
        step_job = "job-000000000000002b"
        self._spawn_replica("fail-wf-runner", job_id=runner_job)
        self._spawn_replica("fail-wf-s-boom", job_id=step_job)

        run_handle = DeployedWorkflow("fail-wf", client=self.client, data_client=self.data).start(99)
        with self.assertRaises(WorkflowRunError) as ctx:
            run_handle.wait(timeout=30.0)
        self.assertIn("permanent failure on 99", str(ctx.exception))
        self.assertEqual(ctx.exception.runner_job_id, runner_job)
        self.assertIsNotNone(ctx.exception.record)
        assert ctx.exception.record is not None
        self.assertEqual(ctx.exception.record.status, WorkflowRunRecordStatus.FAILED)
        self.assertEqual(ctx.exception.record.steps[0].attempt, 2)
        self.assertEqual(ctx.exception.record.steps[0].status, WorkflowStepStatus.FAILED)
        self.assertEqual(ctx.exception.record.steps[0].job_id, step_job)

    def test_deploy_workflow_validation_and_update(self) -> None:
        spec = importlib.util.spec_from_file_location("wf_app", self.mod_path)
        mod = importlib.util.module_from_spec(spec)
        sys.modules["wf_app"] = mod
        self.addCleanup(sys.modules.pop, "wf_app", None)
        spec.loader.exec_module(mod)

        with self.assertRaises(ValueError):
            deploy_workflow(
                mod.two_step_pipeline,
                steps={},
                name="empty-wf",
                image="ubuntu",
                client=self.client,
                data_client=self.data,
            )
        with self.assertRaises(ValueError):
            deploy_workflow(
                mod.two_step_pipeline,
                steps={"a_b": mod.step_double, "a-b": mod.step_add_ten_flaky},
                name="collide-wf",
                image="ubuntu",
                client=self.client,
                data_client=self.data,
            )

        first = deploy_workflow(
            mod.two_step_pipeline,
            steps={"double": mod.step_double, "add-ten": mod.step_add_ten_flaky},
            name="update-wf",
            image="ubuntu",
            client=self.client,
            data_client=self.data,
        )
        second = deploy_workflow(
            mod.two_step_pipeline,
            steps={"double": mod.step_double, "add-ten": mod.step_add_ten_flaky},
            name="update-wf",
            image="ubuntu",
            client=self.client,
            data_client=self.data,
        )
        self.assertEqual(first.workflow.generation, 1)
        self.assertEqual(second.workflow.generation, 2)
        self.assertEqual(second.runner_function.revision, 2)

    def test_body_error_after_retried_step_and_multibyte_utf8_truncation(self) -> None:
        """Regression for stale `last_failed` + multi-byte UTF-8 error truncation."""
        spec = importlib.util.spec_from_file_location("wf_app", self.mod_path)
        mod = importlib.util.module_from_spec(spec)
        sys.modules["wf_app"] = mod
        self.addCleanup(sys.modules.pop, "wf_app", None)
        spec.loader.exec_module(mod)

        deploy_workflow(
            mod.two_step_pipeline,
            steps={"double": mod.step_double, "add-ten": mod.step_add_ten_flaky},
            name="utf8-err-wf",
            image="ubuntu",
            python=sys.executable,
            max_retries=2,
            client=self.client,
            data_client=self.data,
        )
        step_job = "job-0000000000000031"
        self._spawn_replica("utf8-err-wf-s-add-ten", job_id=step_job)

        run_rec = self.client.start_workflow_run("utf8-err-wf")
        runner_env = self.api_srv.functions["utf8-err-wf-runner"]["env"]
        steps_map = json.loads(runner_env[workflow_runner.ENV_WORKFLOW_STEPS])

        def flaky_step_then_utf8_body_crash(x: int) -> int:
            rid = workflow_runner.current_workflow_run_id()
            # Fails attempt 1, succeeds attempt 2 (leaves step attempt=2 on API).
            workflow_runner.workflow_step("add-ten", x, rid)
            # Body then raises a >1024-byte multi-byte UTF-8 error outside workflow_step.
            raise RuntimeError("🔥" * 400)

        raw_item = workflow_runner.encode_run_item(
            run_id=run_rec.run_id,
            args=pickle.dumps(((7,), {}), protocol=pickle.HIGHEST_PROTOCOL),
            deadline_unix_ms=int((time.time() + 30.0) * 1000),
        )
        ran = workflow_runner.run_workflow_item(
            flaky_step_then_utf8_body_crash,
            raw_item,
            workflow_name="utf8-err-wf",
            steps_map=steps_map,
            attempts=1,
            namespace=NAMESPACE,
            job_id="job-0000000000000030",
            tenant_id=None,
            default_max_retries=2,
            api_client=self.client,
            data_client=self.data,
        )
        self.assertTrue(ran)
        rec = self.client.get_workflow_run("utf8-err-wf", run_rec.run_id)
        self.assertEqual(rec.status, WorkflowRunRecordStatus.FAILED)
        steps_by_key = {s.step_key: s for s in rec.steps}
        self.assertEqual(steps_by_key["add-ten"].status, WorkflowStepStatus.SUCCEEDED)
        self.assertEqual(steps_by_key["add-ten"].attempt, 2)
        self.assertIn("__run__", steps_by_key)
        self.assertEqual(steps_by_key["__run__"].status, WorkflowStepStatus.FAILED)
        self.assertLessEqual(len((steps_by_key["__run__"].error or "").encode("utf-8")), 1024)

        run_handle = DeployedWorkflow("utf8-err-wf", client=self.client, data_client=self.data).get_run(
            run_rec.run_id
        )
        with self.assertRaises(WorkflowRunError) as err_ctx:
            run_handle.wait(timeout=10.0)
        self.assertIn("🔥", str(err_ctx.exception))

    def test_replay_mirrors_committed_step_and_run_terminal_repairs_future(self) -> None:
        """Regression for mirroring replayed steps to API and repairing Future after crash."""
        spec = importlib.util.spec_from_file_location("wf_app", self.mod_path)
        mod = importlib.util.module_from_spec(spec)
        sys.modules["wf_app"] = mod
        self.addCleanup(sys.modules.pop, "wf_app", None)
        spec.loader.exec_module(mod)

        deploy_workflow(
            mod.two_step_pipeline,
            steps={"double": mod.step_double, "add-ten": mod.step_add_ten_flaky},
            name="repair-wf",
            image="ubuntu",
            python=sys.executable,
            max_retries=2,
            client=self.client,
            data_client=self.data,
        )
        runner_env = self.api_srv.functions["repair-wf-runner"]["env"]
        steps_map = json.loads(runner_env[workflow_runner.ENV_WORKFLOW_STEPS])

        # Part A: step committed to steps_dict BEFORE API record_workflow_step (simulated crash).
        run1 = self.client.start_workflow_run("repair-wf")
        val_bytes = pickle.dumps(14, protocol=pickle.HIGHEST_PROTOCOL)
        digest = hashlib.sha256(val_bytes).hexdigest()
        Dict(
            workflow_runner.run_steps_dict_name("repair-wf", run1.run_id),
            namespace=NAMESPACE,
            codec="bytes",
            data_client=self.data,
        ).put(
            "double",
            pickle.dumps(
                {
                    "value_bytes": val_bytes,
                    "output_digest": digest,
                    "attempt": 1,
                    "job_id": "job-0000000000000041",
                },
                protocol=pickle.HIGHEST_PROTOCOL,
            ),
        )
        # Note: no step replica spawned! Replay must NOT call the replica, yet MUST mirror to API.
        raw_item = workflow_runner.encode_run_item(
            run_id=run1.run_id,
            args=pickle.dumps(((7,), {}), protocol=pickle.HIGHEST_PROTOCOL),
            deadline_unix_ms=int((time.time() + 30.0) * 1000),
        )

        def single_step_body(x: int) -> int:
            return workflow_runner.workflow_step("double", x, workflow_runner.current_workflow_run_id())

        self.assertTrue(
            workflow_runner.run_workflow_item(
                single_step_body,
                raw_item,
                workflow_name="repair-wf",
                steps_map=steps_map,
                attempts=2,
                namespace=NAMESPACE,
                job_id="job-0000000000000042",
                tenant_id=None,
                default_max_retries=2,
                api_client=self.client,
                data_client=self.data,
            )
        )
        rec1 = self.client.get_workflow_run("repair-wf", run1.run_id)
        self.assertEqual(rec1.status, WorkflowRunRecordStatus.SUCCEEDED)
        steps_by_key = {s.step_key: s for s in rec1.steps}
        self.assertEqual(steps_by_key["double"].job_id, "job-0000000000000041")
        self.assertEqual(steps_by_key["double"].output_digest, digest)

        # Part B: crash after outputs_dict.put + complete_run, before Future.result.
        run2 = self.client.start_workflow_run("repair-wf")
        handle2 = Future(
            workflow_runner.run_output_future_name("repair-wf", run2.run_id),
            namespace=NAMESPACE,
            codec="bytes",
            data_client=self.data,
        )
        out_bytes = pickle.dumps(123, protocol=pickle.HIGHEST_PROTOCOL)
        out_digest = hashlib.sha256(out_bytes).hexdigest()
        encoded_out = workflow_runner.encode_run_output(
            ok=True,
            payload=out_bytes,
            output_digest=out_digest,
            runner_job_id="job-0000000000000043",
            runner_attempt=1,
        )
        Dict(
            workflow_runner.run_output_dict_name("repair-wf"),
            namespace=NAMESPACE,
            codec="bytes",
            data_client=self.data,
        ).put(run2.run_id, encoded_out)
        rvisor.admin.AdminClient.record_workflow_step(
            self.client,  # type: ignore[arg-type]
            "repair-wf",
            run2.run_id,
            "__run__",
            status=WorkflowStepStatus.SUCCEEDED,
            attempt=1,
            output_digest=out_digest,
            job_id="job-0000000000000043",
            complete_run=WorkflowRunRecordStatus.SUCCEEDED,
        )
        raw_item2 = workflow_runner.encode_run_item(
            run_id=run2.run_id,
            args=pickle.dumps(((), {}), protocol=pickle.HIGHEST_PROTOCOL),
            deadline_unix_ms=int((time.time() + 30.0) * 1000),
        )
        # Redelivered item hits 409 run_terminal and repairs the unresolved Future.
        self.assertTrue(
            workflow_runner.run_workflow_item(
                single_step_body,
                raw_item2,
                workflow_name="repair-wf",
                steps_map=steps_map,
                attempts=2,
                namespace=NAMESPACE,
                job_id="job-0000000000000044",
                tenant_id=None,
                default_max_retries=2,
                api_client=self.client,
                data_client=self.data,
            )
        )
        self.assertEqual(handle2.get(timeout=5.0), encoded_out)

    def test_start_pickles_before_creating_run_and_expired_item_fails_cleanly(self) -> None:
        """Unpicklable args must not orphan a run; expired items must mark the run failed."""
        spec = importlib.util.spec_from_file_location("wf_app", self.mod_path)
        mod = importlib.util.module_from_spec(spec)
        sys.modules["wf_app"] = mod
        self.addCleanup(sys.modules.pop, "wf_app", None)
        spec.loader.exec_module(mod)

        deploy_workflow(
            mod.two_step_pipeline,
            steps={"double": mod.step_double, "add-ten": mod.step_add_ten_flaky},
            name="edge-wf",
            image="ubuntu",
            python=sys.executable,
            client=self.client,
            data_client=self.data,
        )
        runs_before = len(self.api_srv.runs)
        with self.assertRaises((TypeError, pickle.PicklingError, AttributeError)):
            DeployedWorkflow("edge-wf", client=self.client, data_client=self.data).start(lambda x: x)
        self.assertEqual(len(self.api_srv.runs), runs_before)

        run_rec = self.client.start_workflow_run("edge-wf")
        expired_item = workflow_runner.encode_run_item(
            run_id=run_rec.run_id,
            args=pickle.dumps(((1,), {}), protocol=pickle.HIGHEST_PROTOCOL),
            deadline_unix_ms=int((time.time() - 5.0) * 1000),
        )
        self.assertTrue(
            workflow_runner.run_workflow_item(
                mod.two_step_pipeline,
                expired_item,
                workflow_name="edge-wf",
                steps_map={},
                attempts=1,
                namespace=NAMESPACE,
                job_id="job-0000000000000051",
                tenant_id=None,
                default_max_retries=0,
                api_client=self.client,
                data_client=self.data,
            )
        )
        rec = self.client.get_workflow_run("edge-wf", run_rec.run_id)
        self.assertEqual(rec.status, WorkflowRunRecordStatus.FAILED)
        with self.assertRaises(WorkflowRunError) as err_ctx:
            DeployedWorkflow("edge-wf", client=self.client, data_client=self.data).get_run(
                run_rec.run_id
            ).wait(timeout=5.0)
        self.assertIn("deadline exceeded", str(err_ctx.exception))


if __name__ == "__main__":
    unittest.main()
