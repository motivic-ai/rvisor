"""Deployed Python Function (`fn`) and Workflow (`wf`) tiers on a real stack."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time

from harness import (
    CaseResult,
    _REPO_ROOT,
    _SDK_SRC,
    _run_case,
    _safe_data_url,
    resolve_api_key,
    resolve_api_url,
    rvisor,
)
from rvisor.deploy import deploy_function

_FN_MODULE = """import time


def work(x, nap=0.0):
    time.sleep(nap)
    return x * 2
"""
_FN_CALLER = """import json, sys, time
from rvisor.deploy import DeployedFunction, FunctionDeadlineError
fn = DeployedFunction(sys.argv[1], tenant_id=int(sys.argv[2]))
start = time.monotonic()
try:
    r = fn.call(*json.loads(sys.argv[3]), _deadline=float(sys.argv[4]))
    out = {"value": r.value, "job_id": r.job_id, "attempts": r.attempts}
except FunctionDeadlineError as exc:
    out = {"deadline": str(exc)}
out["seconds"] = time.monotonic() - start
print(json.dumps(out))
"""
_FN_TENANT = 1


def run_fn_tier(*, strict: bool, python_image: bool) -> list[CaseResult]:
    """A deployed Python Function on a real stack: deployed by this process, called from fresh
    ones. Needs the image alias `ubuntu` to hold Python and the SDK (`e2e/python_image.py`)."""
    why = None
    if not python_image:
        why = "needs a stack whose `ubuntu` image holds Python and the SDK (e2e/python_image.py)"
    elif not _safe_data_url():
        why = "needs RVISOR_DATA_URL, the data service the stack's guests use"
    if why:
        return [CaseResult("fn", "deployed_function", "fail" if strict else "skip", 0.0, why)]

    def call(name: str, args: list, deadline: float) -> dict:
        """One call from a new Python process, as another program would make it."""
        proc = subprocess.run(
            [sys.executable, "-B", "-c", _FN_CALLER, name, str(_FN_TENANT), json.dumps(args), str(deadline)],
            capture_output=True, text=True, timeout=deadline + 60,
            env={**os.environ, "PYTHONPATH": _SDK_SRC},
        )
        if proc.returncode != 0:
            raise AssertionError(f"caller process exited {proc.returncode}: {proc.stderr[-400:]}")
        return json.loads(proc.stdout)

    def case_deployed_function() -> str:
        client = rvisor.Client()
        name = f"e2e-fn-{secrets.token_hex(4)}"
        with rvisor.Sandbox(image="ubuntu", argv=["/bin/sleep", "60"]) as probe:
            res = probe.exec("/usr/bin/python3", "-c", "import rvisor.replica", env={"PYTHONPATH": "/app"})
            if res.exit_code != 0:
                raise AssertionError(f"the `ubuntu` image cannot import the SDK: {res.stderr[-200:]}")
        with tempfile.TemporaryDirectory(prefix="rvisor-e2e-fn-") as tmp:
            path = Path(tmp) / "e2e_fn_app.py"
            path.write_text(_FN_MODULE, encoding="utf-8")
            spec = importlib.util.spec_from_file_location("e2e_fn_app", path)
            module = importlib.util.module_from_spec(spec)
            sys.modules["e2e_fn_app"] = module
            try:
                spec.loader.exec_module(module)
                pool = deploy_function(
                    module.work, name=name, image="ubuntu", python="/usr/bin/python3", env={"PYTHONPATH": "/app"},
                    tenant_id=_FN_TENANT, min_replicas=0, max_replicas=1,
                )
            finally:
                sys.modules.pop("e2e_fn_app", None)
        try:
            status = client.get_function_status(name, tenant_id=_FN_TENANT)
            before = sum(r.starting + r.ready for r in status.revisions)
            if before != 0 or not pool.spec_digest:
                raise AssertionError(f"expected no replica and a composed spec after deploy: {before}, {pool.spec_digest!r}")

            cold = call(name, [21], 120.0)
            if cold.get("value") != 42 or not cold.get("job_id"):
                raise AssertionError(f"cold call: {cold}")
            job = client.get_sandbox(cold["job_id"])
            if job.state != "running":
                raise AssertionError(f"the job that answered, {cold['job_id']}, is {job.state}")

            warm = call(name, [4], 30.0)
            if (warm.get("value"), warm.get("job_id")) != (8, cold["job_id"]):
                raise AssertionError(f"warm call did not reuse the replica: {warm} after {cold}")
            status = client.get_function_status(name, tenant_id=_FN_TENANT)
            replicas = sum(r.starting + r.ready for r in status.revisions)
            if replicas != 1:
                raise AssertionError(f"expected one replica, the status says {replicas}")

            late = call(name, [1, 30.0], 2.0)
            if "deadline" not in late or not 1.9 <= late["seconds"] < 8.0:
                raise AssertionError(f"a 30 s call with a 2 s deadline: {late}")
            after = call(name, [5], 20.0)
            if (after.get("value"), after.get("job_id")) != (10, cold["job_id"]) or after["seconds"] > 15.0:
                raise AssertionError(f"the replica was not free after the deadline: {after}")
            return (
                f"job={cold['job_id']} cold={cold['seconds']:.2f}s warm={warm['seconds']:.3f}s "
                f"deadline(2s)={late['seconds']:.2f}s next={after['seconds']:.3f}s"
            )
        finally:
            try:
                client.delete_function(name, tenant_id=_FN_TENANT)
            finally:
                client.close()

    return [_run_case("fn", "deployed_function_cold_warm_deadline", case_deployed_function, strict=strict)]


def _host_reachable_ipv4() -> str | None:
    """Return a non-loopback host IPv4 address reachable from guest sandboxes via host uplink."""
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.connect(("192.0.2.1", 80))
            ip = s.getsockname()[0]
            if ip and not ip.startswith("127."):
                return ip
    except OSError:
        pass
    try:
        ip = socket.gethostbyname(socket.gethostname())
        if ip and not ip.startswith("127."):
            return ip
    except OSError:
        pass
    return None


_WF_MODULE = """import rvisor
from rvisor.workflow_runner import current_workflow_run_id, workflow_step

_TENANT_NS = "tenant-1"


def step_double(x, run_id):
    counts = rvisor.Dict("e2e-wf-step1-counts", namespace=_TENANT_NS, codec="bytes")
    raw = counts.get(run_id)
    n = int(raw.decode("ascii")) + 1 if raw is not None else 1
    counts.put(run_id, str(n).encode("ascii"))
    return x * 2


def step_add_ten_flaky(x, run_id):
    marker = rvisor.Dict("e2e-wf-step2-flaky", namespace=_TENANT_NS, codec="bytes")
    if marker.get(run_id) is None:
        marker.put(run_id, b"1")
        raise RuntimeError("forced transient step2 failure on attempt 1")
    return x + 10


def two_step_pipeline(x):
    run_id = current_workflow_run_id()
    doubled = workflow_step("double", x, run_id)
    return workflow_step("add-ten", doubled, run_id)
"""

_WF_SUBMITTER = """import importlib.util, json, sys, time
from rvisor.workflow_deploy import DeployedWorkflow, deploy_workflow

wf_name, mod_path, tenant_id = sys.argv[1], sys.argv[2], int(sys.argv[3])
spec = importlib.util.spec_from_file_location("e2e_wf_app", mod_path)
mod = importlib.util.module_from_spec(spec)
sys.modules["e2e_wf_app"] = mod
spec.loader.exec_module(mod)

t0 = time.monotonic()
deploy_workflow(
    mod.two_step_pipeline,
    steps={"double": mod.step_double, "add-ten": mod.step_add_ten_flaky},
    name=wf_name,
    image="ubuntu",
    python="/usr/bin/python3",
    env={"PYTHONPATH": "/app"},
    tenant_id=tenant_id,
    max_retries=2,
    runner_pool={"min_replicas": 0, "max_replicas": 1},
    step_pool={"min_replicas": 0, "max_replicas": 1},
)
deploy_s = time.monotonic() - t0
t1 = time.monotonic()
run = DeployedWorkflow(wf_name, tenant_id=tenant_id).start(21, _deadline=180.0)
submit_s = time.monotonic() - t1
print(json.dumps({"run_id": run.run_id, "deploy_s": deploy_s, "submit_s": submit_s}))
"""

_WF_READER = """import json, sys, time
from rvisor.workflow_deploy import DeployedWorkflow

wf_name, run_id, tenant_id = sys.argv[1], sys.argv[2], int(sys.argv[3])
t0 = time.monotonic()
res = DeployedWorkflow(wf_name, tenant_id=tenant_id).get_run(run_id).wait(timeout=180.0)
wait_s = time.monotonic() - t0
print(json.dumps({
    "value": res.value,
    "output_digest": res.output_digest,
    "wait_s": wait_s,
    "status": res.record.status.value,
    "runner_job_id": res.record.runner_job_id,
    "runner_attempt": res.record.runner_attempt,
    "steps": [
        {
            "step_key": s.step_key,
            "attempt": s.attempt,
            "status": s.status.value,
            "job_id": s.job_id,
            "output_digest": s.output_digest,
        }
        for s in res.record.steps
    ],
    "journal": res.journal,
}))
"""


def run_wf_tier(*, strict: bool, python_image: bool) -> list[CaseResult]:
    """Deployed two-step Workflow (#1932): Process A deploys & starts a run then exits;
    step 2 forces one retry; Process B retrieves verified output, job IDs, and journal by run_id."""
    why = None
    if not python_image:
        why = "needs a stack whose `ubuntu` image holds Python and the SDK (e2e/python_image.py)"
    elif not _safe_data_url():
        why = "needs RVISOR_DATA_URL, the data service the stack's guests use"
    if why:
        return [CaseResult("wf", "deployed_workflow_two_step_retry", "fail" if strict else "skip", 0.0, why)]

    def case_deployed_workflow() -> str:
        client = rvisor.Client()
        data = rvisor.DataClient()
        wf_name = f"e2e-wf-{secrets.token_hex(4)}"
        sub_env = {**os.environ, "PYTHONPATH": _SDK_SRC, "PYTHONDONTWRITEBYTECODE": "1"}

        try:
            with rvisor.Sandbox(image="ubuntu", argv=["/bin/sleep", "60"]) as probe:
                res = probe.exec(
                    "/usr/bin/python3", "-c", "import rvisor.workflow_runner", env={"PYTHONPATH": "/app"}
                )
                if res.exit_code != 0:
                    raise AssertionError(
                        f"the `ubuntu` image cannot import rvisor.workflow_runner: {res.stderr[-200:]}"
                    )

            with tempfile.TemporaryDirectory(prefix="rvisor-e2e-wf-") as tmp:
                mod_path = Path(tmp) / "e2e_wf_app.py"
                mod_path.write_text(_WF_MODULE, encoding="utf-8")

                # Process A: deploy workflow, start run, print run_id, and EXIT.
                proc_a = subprocess.run(
                    [sys.executable, "-B", "-c", _WF_SUBMITTER, wf_name, str(mod_path), str(_FN_TENANT)],
                    capture_output=True,
                    text=True,
                    timeout=120.0,
                    env=sub_env,
                    check=False,
                )
                if proc_a.returncode != 0:
                    raise AssertionError(f"submitter process exited {proc_a.returncode}: {proc_a.stderr[-600:]}")
                sub = json.loads(proc_a.stdout)
                run_id = sub["run_id"]

            # Process A has exited and its tempdir is gone; Process B attaches with ONLY (wf_name, run_id).
            proc_b = subprocess.run(
                [sys.executable, "-B", "-c", _WF_READER, wf_name, run_id, str(_FN_TENANT)],
                capture_output=True,
                text=True,
                timeout=200.0,
                env=sub_env,
                check=False,
            )
            if proc_b.returncode != 0:
                raise AssertionError(f"reader process exited {proc_b.returncode}: {proc_b.stderr[-600:]}")
            out = json.loads(proc_b.stdout)

            if out["value"] != 52:
                raise AssertionError(f"expected verified output 52, got {out}")
            if out["status"] != "succeeded":
                raise AssertionError(f"expected succeeded run status, got {out}")
            runner_job = out.get("runner_job_id")
            if not runner_job or out.get("runner_attempt") != 1:
                raise AssertionError(f"missing runner identity: {out}")

            steps = {s["step_key"]: s for s in out["steps"]}
            s1, s2 = steps.get("double"), steps.get("add-ten")
            if not s1 or s1["attempt"] != 1 or s1["status"] != "succeeded" or not s1["job_id"]:
                raise AssertionError(f"unexpected step1 record: {s1}")
            if not s2 or s2["attempt"] != 2 or s2["status"] != "succeeded" or not s2["job_id"]:
                raise AssertionError(f"unexpected step2 record: {s2}")
            if len({runner_job, s1["job_id"], s2["job_id"]}) != 3:
                raise AssertionError(
                    f"expected distinct runner/step1/step2 replica jobs, got runner={runner_job} s1={s1['job_id']} s2={s2['job_id']}"
                )

            # Verify every scheduled job ID is a real control-plane job.
            for label, jid in (("runner", runner_job), ("step1", s1["job_id"]), ("step2", s2["job_id"])):
                sb_info = client.get_sandbox(jid)
                if sb_info.job_id != jid:
                    raise AssertionError(f"{label} job lookup mismatch: {sb_info}")

            # Verify durable journal shows step1 once and step2 failed -> succeeded.
            journal = out["journal"]
            if len(journal) != 3:
                raise AssertionError(f"expected 3 journal events, got {journal}")
            if (journal[0]["step_key"], journal[0]["attempt"], journal[0]["status"]) != ("double", 1, "succeeded"):
                raise AssertionError(f"unexpected journal[0]: {journal[0]}")
            if (journal[1]["step_key"], journal[1]["attempt"], journal[1]["status"]) != ("add-ten", 1, "failed"):
                raise AssertionError(f"unexpected journal[1]: {journal[1]}")
            if (journal[2]["step_key"], journal[2]["attempt"], journal[2]["status"]) != ("add-ten", 2, "succeeded"):
                raise AssertionError(f"unexpected journal[2]: {journal[2]}")

            # Independent side-effect counter inside step1 proves step1 ran literally once.
            step1_count = rvisor.Dict(
                "e2e-wf-step1-counts", namespace=f"tenant-{_FN_TENANT}", codec="bytes", data_client=data
            ).get(run_id)
            if step1_count != b"1":
                raise AssertionError(f"expected step1 execution count b'1', got {step1_count!r}")

            return (
                f"run_id={run_id} value=52 runner={runner_job} step1={s1['job_id']}(att=1) "
                f"step2={s2['job_id']}(att=2) deploy={sub['deploy_s']:.2f}s "
                f"submit={sub['submit_s']:.2f}s wait={out['wait_s']:.2f}s"
            )
        finally:
            try:
                client.delete_workflow(wf_name, tenant_id=_FN_TENANT)
            except rvisor.RvisorError:
                pass
            for fn_name in (f"{wf_name}-runner", f"{wf_name}-s-double", f"{wf_name}-s-add-ten"):
                try:
                    client.delete_function(fn_name, tenant_id=_FN_TENANT)
                except rvisor.RvisorError:
                    pass
            data.close()
            client.close()

    return [_run_case("wf", "deployed_workflow_two_step_retry", case_deployed_workflow, strict=strict)]


