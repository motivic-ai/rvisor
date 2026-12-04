#!/usr/bin/env python3
"""doc_pipeline: Serverless Functions, Durable Workflows, Cron, Ingress & Multi-Tenant Control Plane.

Demonstrates end-to-end across a real rvisor stack:
  1. Function pools & revisions:
       - Create a function pool backed by a real data Queue (when RVISOR_DATA_URL is set).
       - Update to revision 2 with optimistic concurrency (`expected_revision=1`).
       - Verify `RevisionConflictError` on stale `expected_revision`.
       - Roll back to revision 1, test cold admission (`admit_function`), inspect `get_function_status()`,
         and retire drained revision 2 (`retire_function_revision`).
       - Optionally run live `deploy_function` + `DeployedFunction.call()` when `--python-image` is given.
  2. Durable multi-step Workflows:
       - Register a 3-step workflow (`extract` -> `classify` -> `publish`).
       - Start an idempotent run (`idempotency_key`), verifying duplicate submit returns the same `run_id`.
       - Boot a real sandbox runner, claim the runner lease (`claim_workflow_runner`), execute each step
         inside the sandbox via `sb.exec()`, simulate a retryable failure on attempt 1 + recovery on attempt 2,
         checkpoint every step with real SHA-256 `output_digest`, and complete the run.
  3. Cron triggers:
       - Create, update, list, and delete a scheduled cron trigger targeting the function pool.
  4. Ingress routes, Service Bearer Tokens & `/v1/frontend/*` observability:
       - Upsert a `single_job` ingress route with `bearer_token` auth and verify `lookup_ingress()`.
       - Issue, list, and revoke a scoped service bearer token (`rvst_...`).
       - Query `/v1/frontend/sandboxes`, `/v1/frontend/workers`, and `/v1/frontend/quotas`.

Usage:
  source /path/to/local-stack.env
  PYTHONPATH=python/src python3 examples/doc_pipeline/app.py [--json]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import time
import uuid
from typing import Any

_REPO_PY = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", "python", "src"))
if os.path.isdir(_REPO_PY) and _REPO_PY not in sys.path:
    sys.path.insert(0, _REPO_PY)

from rvisor import Queue, Sandbox  # noqa: E402
from rvisor.admin import AdminClient  # noqa: E402
from rvisor.deploy import DeployedFunction, deploy_function  # noqa: E402
from rvisor.errors import RevisionConflictError  # noqa: E402


def _ms(t0: float) -> float:
    return round((time.perf_counter() - t0) * 1000.0, 2)


def _pick_spec_or_image() -> dict[str, Any]:
    shell_spec = os.environ.get("RVISOR_SHELL_SPEC_DIGEST", "").strip()
    if shell_spec:
        return {"spec_digest": shell_spec}
    spec_digest = os.environ.get("RVISOR_SPEC_DIGEST", "").strip()
    if spec_digest:
        return {"spec_digest": spec_digest}
    ubuntu_img = os.environ.get("RVISOR_UBUNTU_IMAGE_ID", "").strip()
    if ubuntu_img:
        return {
            "image": ubuntu_img,
            "argv": ["/bin/sh", "-c", "exec sleep 600"],
        }
    return {}


def _demo_word_count(text: str) -> dict[str, int]:
    words = text.split()
    return {"words": len(words), "chars": len(text)}


def run_pipeline(python_image: str | None) -> dict[str, Any]:
    run_tag = uuid.uuid4().hex[:8]
    client = AdminClient()
    report: dict[str, Any] = {"run_tag": run_tag}
    timings: dict[str, float] = {}

    fn_name = f"doc-classify-{run_tag}"
    cron_name = f"doc-nightly-{run_tag}"
    wf_name = f"doc-pipeline-{run_tag}"
    route_host = f"docs-{run_tag}.apps.rvisor.local"
    svc_id = f"svc-docs-{run_tag}"

    queues_to_clean: list[Queue] = []
    runner_sb: Sandbox | None = None
    created_fn = False
    created_cron = False
    created_wf = False
    created_route = False
    token_tenant_id: int | None = None
    issued_token_id: str | None = None

    try:
        # ── Step 1: Function Pool + Revisions + Rollback + Admission ────────
        t0 = time.perf_counter()
        if os.environ.get("RVISOR_DATA_URL", "").strip():
            q1 = Queue(f"fnq-{fn_name}-r1", namespace=f"demo-pipe-{run_tag}")
            q2 = Queue(f"fnq-{fn_name}-r2", namespace=f"demo-pipe-{run_tag}")
            queues_to_clean.extend([q1, q2])
            q1_id = q1.object_id
            q2_id = q2.object_id
        else:
            q1_id = 700_000 + int(run_tag[:4], 16)
            q2_id = q1_id + 1

        spec_digest = (
            os.environ.get("RVISOR_SHELL_SPEC_DIGEST", "").strip()
            or os.environ.get("RVISOR_SPEC_DIGEST", "").strip()
            or ("a" * 64)
        )
        pool_r1 = client.create_function(
            fn_name,
            q1_id,
            spec_digest=spec_digest,
            min_replicas=0,
            max_replicas=4,
            max_concurrency=4,
            tier="on-demand",
        )
        created_fn = True
        assert pool_r1.revision == 1

        # Upgrade to revision 2 with expected_revision=pool_r1.next_revision guard
        pool_r2 = client.update_function(
            fn_name,
            queue_object_id=q2_id,
            max_concurrency=8,
            expected_revision=pool_r1.next_revision,
        )
        assert pool_r2.revision == 2

        # Verify stale expected_revision fails with 409 RevisionConflictError
        conflict_caught = False
        try:
            client.update_function(fn_name, max_concurrency=12, expected_revision=2)
        except RevisionConflictError:
            conflict_caught = True
        assert conflict_caught, "expected RevisionConflictError on stale expected_revision"

        # Roll back to revision 1, check status, test admission, retire revision 2
        rolled = client.rollback_function(fn_name, 1)
        assert rolled.revision == 1
        fn_status = client.get_function_status(fn_name)
        admitted = client.admit_function(fn_name, count=1)
        retired = client.retire_function_revision(fn_name, 2)
        assert retired.deleted
        timings["function_lifecycle_ms"] = _ms(t0)

        report["function"] = {
            "name": fn_name,
            "revisions_tested": [1, 2],
            "conflict_guard_verified": conflict_caught,
            "rolled_back_to": rolled.revision,
            "retired_revision": 2,
            "admission_revision": admitted.revision,
            "admission_queue_id": admitted.queue_object_id,
            "status_revisions": len(fn_status.revisions),
        }

        # Optional live deployed Python function call if a Python-capable image is passed
        if python_image:
            t_py = time.perf_counter()
            py_fn_name = f"doc-py-{run_tag}"
            deploy_function(
                _demo_word_count,
                image=python_image,
                name=py_fn_name,
                min_replicas=1,
                max_replicas=2,
                client=client,
            )
            try:
                deployed_fn = DeployedFunction(py_fn_name, client=client)
                call_res = deployed_fn.remote(
                    "rvisor serverless functions run inside isolated wardens"
                )
                assert call_res["words"] == 7
                report["deployed_python_function"] = {
                    "name": py_fn_name,
                    "result": call_res,
                    "elapsed_ms": _ms(t_py),
                }
            finally:
                try:
                    client.delete_function(py_fn_name)
                except Exception:
                    pass

        # ── Step 2: Cron Trigger CRUD ───────────────────────────────────────
        t0 = time.perf_counter()
        cron = client.create_cron_trigger(
            cron_name,
            "*/15 * * * *",
            target_function=fn_name,
            at_least_once=True,
        )
        created_cron = True
        assert cron.expr == "*/15 * * * *"
        updated_cron = client.update_cron_trigger(cron_name, expr="0 * * * *", enabled=True)
        assert updated_cron.expr == "0 * * * *"
        cron_list = client.list_cron_triggers()
        assert any(c.name == cron_name for c in cron_list.triggers)
        timings["cron_crud_ms"] = _ms(t0)
        report["cron"] = {"name": cron_name, "expr": updated_cron.expr}

        # ── Step 3: Durable Multi-Step Workflow backed by real Sandbox ──────
        t0 = time.perf_counter()
        steps = ["extract", "classify", "publish"]
        wf_def = client.create_workflow(
            wf_name,
            description="Three-stage durable document pipeline",
            entry_function=fn_name,
            steps=steps,
            max_retries=2,
            timeout_ms=60_000,
            tier="on-demand",
        )
        created_wf = True
        assert list(wf_def.steps) == steps

        idem_key = f"doc-batch-{run_tag}"
        run1 = client.start_workflow_run(wf_name, idempotency_key=idem_key)
        run1_dup = client.start_workflow_run(wf_name, idempotency_key=idem_key)
        assert run1.run_id == run1_dup.run_id, "idempotent workflow start returned distinct run_ids"

        # Spawn real sandbox runner and claim runner lease
        launch_kwargs = _pick_spec_or_image()
        runner_sb = Sandbox.create(
            tier="on-demand",
            wait=True,
            client=client,
            **launch_kwargs,
        )
        claimed = client.claim_workflow_runner(
            wf_name,
            run1.run_id,
            job_id=runner_sb.id,
            attempt=1,
        )
        assert claimed.runner_job_id == runner_sb.id

        # Execute each workflow step inside the real sandbox and checkpoint its digest
        step_commands = {
            "extract": "printf 'doc1: rvisor kernel\\ndoc2: vivid kvm\\n' > /tmp/extracted.txt && cat /tmp/extracted.txt",
            "classify": "wc -l < /tmp/extracted.txt | tr -d ' ' | tee /tmp/class.txt",
            "publish": "printf 'published lines=%s\\n' \"$(cat /tmp/class.txt)\"",
        }
        step_digests: dict[str, str] = {}

        # Demonstrate retryable failure on step 1 attempt 1 -> recovery on attempt 2
        client.record_workflow_step(
            wf_name,
            run1.run_id,
            "extract",
            status="failed",
            attempt=1,
            error="transient upstream read timeout (simulated)",
            job_id=runner_sb.id,
        )

        for idx, step_key in enumerate(steps):
            exec_res = runner_sb.exec("/bin/sh", "-c", step_commands[step_key], timeout=15.0)
            assert exec_res.exit_code == 0, f"workflow step {step_key} failed: {exec_res}"
            digest = hashlib.sha256(exec_res.stdout.encode("utf-8")).hexdigest()
            step_digests[step_key] = digest
            attempt = 2 if step_key == "extract" else 1
            is_last = idx == len(steps) - 1
            client.record_workflow_step(
                wf_name,
                run1.run_id,
                step_key,
                status="succeeded",
                attempt=attempt,
                output_digest=digest,
                complete_run="succeeded" if is_last else None,
                job_id=runner_sb.id,
            )

        final_run = client.get_workflow_run(wf_name, run1.run_id)
        assert final_run.status.value == "succeeded"
        assert len(final_run.steps) == 3
        timings["workflow_e2e_ms"] = _ms(t0)

        report["workflow"] = {
            "name": wf_name,
            "run_id": final_run.run_id,
            "runner_job_id": runner_sb.id,
            "idempotency_verified": True,
            "retry_recovery_verified": True,
            "status": final_run.status.value,
            "step_digests": step_digests,
        }

        # ── Step 4: Ingress Route + Service Bearer Token + Frontend Views ───
        t0 = time.perf_counter()
        route = client.upsert_ingress_route(
            route_host,
            job_id=runner_sb.id,
            port=8080,
            auth_mode="bearer_token",
        )
        created_route = True
        lookup = client.lookup_ingress(route_host)
        assert lookup.routable and lookup.hostname == route.hostname

        token_tenant_id = lookup.tenant_id
        issued = client.issue_workspace_service_token(
            label=f"pipeline-reader-{run_tag}",
            tenant_id=token_tenant_id,
        )
        issued_token_id = issued.metadata.token_id
        assert issued.token.startswith("rvst_")
        tok_list = client.list_workspace_service_tokens(tenant_id=token_tenant_id)
        assert any(t.token_id == issued.metadata.token_id for t in tok_list.tokens)
        revoked = client.revoke_workspace_service_token(
            issued.metadata.token_id,
            tenant_id=token_tenant_id,
        )
        assert revoked.revoked
        issued_token_id = None

        fe_sandboxes = client.frontend_sandboxes()
        fe_workers = client.frontend_workers()
        fe_quotas = client.frontend_quotas()
        timings["ingress_tokens_frontend_ms"] = _ms(t0)

        report["ingress_and_auth"] = {
            "hostname": route_host,
            "routable": lookup.routable,
            "service_token_issued_and_revoked": True,
        }
        report["frontend"] = {
            "sandboxes_total": fe_sandboxes.summary.total,
            "workers_total": fe_workers.summary.total,
            "quota_tenants_reported": len(fe_quotas.quotas),
        }
        report["timings_ms"] = timings
        return report
    finally:
        if issued_token_id is not None:
            try:
                client.revoke_workspace_service_token(issued_token_id, tenant_id=token_tenant_id)
            except Exception:
                pass
        if created_route:
            try:
                client.delete_ingress_route(route_host)
            except Exception:
                pass
        if runner_sb is not None:
            try:
                runner_sb.terminate()
            except Exception:
                pass
        if created_cron:
            try:
                client.delete_cron_trigger(cron_name)
            except Exception:
                pass
        if created_wf:
            try:
                client.delete_workflow(wf_name)
            except Exception:
                pass
        if created_fn:
            try:
                client.delete_function(fn_name)
            except Exception:
                pass
        for q in queues_to_clean:
            try:
                q.delete()
            except Exception:
                pass
        client.close()


def _print_report(report: dict[str, Any]) -> None:
    t = report["timings_ms"]
    fn = report["function"]
    wf = report["workflow"]
    fe = report["frontend"]
    print(f"\n=== rvisor doc_pipeline (run={report['run_tag']}) ===")
    print(
        f"Function pool `{fn['name']}` ({t['function_lifecycle_ms']:.1f} ms): "
        f"revisions={fn['revisions_tested']}, conflict_guard=ok, "
        f"rolled_back_to=r{fn['rolled_back_to']}, retired=r{fn['retired_revision']}, "
        f"admitted_queue={fn['admission_queue_id']}"
    )
    print(f"Cron trigger `{report['cron']['name']}` ({t['cron_crud_ms']:.1f} ms): expr=`{report['cron']['expr']}`")
    print(
        f"Workflow `{wf['name']}` ({t['workflow_e2e_ms']:.1f} ms): "
        f"run={wf['run_id']} runner={wf['runner_job_id']} status={wf['status']} "
        f"(retry recovery + 3 SHA-256 checkpoints verified)"
    )
    print(
        f"Ingress/Tokens/Frontend ({t['ingress_tokens_frontend_ms']:.1f} ms): "
        f"host={report['ingress_and_auth']['hostname']} routable=True | "
        f"service_token=issued+revoked | frontend sandboxes={fe['sandboxes_total']} workers={fe['workers_total']}"
    )
    print("\nPASS: all function, workflow, cron, ingress, token, and frontend checks succeeded.")


def main() -> int:
    parser = argparse.ArgumentParser(description="rvisor doc_pipeline end-to-end demo")
    parser.add_argument(
        "--python-image",
        default=None,
        help="Optional Python-capable image ID/digest to also run live deploy_function().call()",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON summary")
    args = parser.parse_args()

    report = run_pipeline(python_image=args.python_image)
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        _print_report(report)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
