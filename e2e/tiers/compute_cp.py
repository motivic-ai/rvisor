"""Control-plane API test cases for the `compute` E2E tier."""

from __future__ import annotations

import json
import os
import platform
import secrets
import sys
import time
from typing import Any

from harness import (
    CaseResult,
    _BINARY_VERSION,
    _http_request,
    _run_case,
    resolve_api_key,
    rvisor,
)
from rvisor.admin import AdminClient
from rvisor.errors import (
    RevisionConflictError,
    TunnelConflictError,
    TunnelGenerationConflictError,
    TunnelGoneError,
    TunnelNotTokenAuthError,
    UnsupportedOperationError,
)
from rvisor.types import FunctionQueueSample

_FUNCTION_CLEANUP_TIMEOUT_SECS = 10.0


def run_compute_control_plane_cases(
    *,
    api_url: str,
    tag: str,
    strict: bool,
    spec_digest: str | None = None,
    cleanup_timeout_secs: float | None = None,
) -> list[CaseResult]:
    """Run all control-plane HTTP API compute cases (functions, crons, workflows, constraints, tunnels)."""
    results: list[CaseResult] = []
    fn_cleanup_timeout = (
        _FUNCTION_CLEANUP_TIMEOUT_SECS if cleanup_timeout_secs is None else cleanup_timeout_secs
    )

    def case_functions_control_plane_crud() -> str:
        fn_name = f"e2e-fn-pool-{tag}"
        queue_id = 1000 + (int(tag, 16) % 100_000)
        spec_digest = "a" * 64
        with AdminClient() as client:
            created_ok = False
            deleted_ok = False
            try:
                try:
                    created = client.create_function(
                        fn_name,
                        queue_id,
                        image=f"registry.local/{fn_name}:v1",
                        spec_digest=spec_digest,
                        tier="spot",
                        cpu_millis=500,
                        memory_mib=256,
                        target_concurrency=2,
                        min_replicas=0,
                        max_replicas=4,
                        queue_age_target_ms=250,
                    )
                except rvisor.NotFoundError as exc:
                    raise UnsupportedOperationError(
                        501,
                        f"control plane does not implement /v1/functions (HTTP 404: {exc.message})",
                    ) from exc
                created_ok = True
                if (
                    created.name != fn_name
                    or created.queue_object_id != queue_id
                    or created.spec_digest != spec_digest
                    or created.min_replicas != 0
                    or created.max_replicas != 4
                    or created.target_concurrency != 2
                    or created.queue_age_target_ms != 250
                ):
                    raise AssertionError(f"unexpected created function pool: {created}")

                fetched = client.get_function(fn_name)
                if fetched != created:
                    raise AssertionError(f"get_function mismatch: {fetched} != {created}")

                listed = client.list_functions()
                if fn_name not in {f.name for f in listed.functions}:
                    raise AssertionError(f"{fn_name} missing from GET /v1/functions")

                updated = client.update_function(
                    fn_name,
                    min_replicas=1,
                    max_replicas=8,
                    target_concurrency=4,
                    queue_age_target_ms=None,
                )
                if (
                    updated.min_replicas != 1
                    or updated.max_replicas != 8
                    or updated.target_concurrency != 4
                    or updated.queue_age_target_ms is not None
                ):
                    raise AssertionError(f"unexpected updated function pool: {updated}")

                refetched = client.get_function(fn_name)
                if (
                    refetched.min_replicas != 1
                    or refetched.max_replicas != 8
                    or refetched.target_concurrency != 4
                    or refetched.queue_age_target_ms is not None
                ):
                    raise AssertionError(f"updated function pool did not persist on GET: {refetched}")

                internal_note = "internal=skipped(non-admin)"
                try:
                    internal = client.list_internal_functions()
                except rvisor.ApiError as exc:
                    if exc.status != 403:
                        raise
                else:
                    if fn_name not in {f.name for f in internal.functions}:
                        raise AssertionError(f"{fn_name} missing from GET /v1/internal/functions")
                    internal_note = "internal=ok"

                deleted = client.delete_function(fn_name)
                deleted_ok = True
                if not deleted.deleted or deleted.name != fn_name:
                    raise AssertionError(f"unexpected delete_function response: {deleted}")

                try:
                    client.get_function(fn_name)
                except rvisor.ApiError as exc:
                    if exc.status != 404:
                        raise AssertionError(f"expected 404 after delete_function, got {exc.status}")
                else:
                    raise AssertionError(f"deleted function pool {fn_name} still resolved on GET")

                return (
                    f"name={fn_name}, replicas=0..4->1..8, {internal_note}, delete+404=ok"
                )
            finally:
                if created_ok and not deleted_ok:
                    try:
                        client.delete_function(fn_name)
                    except rvisor.RvisorError:
                        pass

    def case_function_revisions_scale_status_and_conflict() -> str:
        effective_spec = spec_digest or os.environ.get("RVISOR_SPEC_DIGEST")
        if not effective_spec:
            raise UnsupportedOperationError(
                501,
                "no seeded cold-boot spec_digest available for function replica scaling",
            )
        fn_name = f"e2e-fn-rev-{tag}"
        queue_id = 2000 + (int(tag, 16) % 100_000)
        alt_queue_id = queue_id + 1
        tid = 60000 + secrets.randbelow(30000)
        with AdminClient() as admin_client:
            try:
                tenant = admin_client.create_tenant(
                    tid,
                    name=f"e2e-fn-rev-{tag}",
                    issue_key=True,
                )
            except (rvisor.NotFoundError, UnsupportedOperationError) as exc:
                raise UnsupportedOperationError(
                    501,
                    f"control plane does not implement /v1/tenants for function revision test: {exc}",
                ) from exc
            if not tenant.api_key:
                raise AssertionError(f"create_tenant({tid}, issue_key=True) returned no api_key")

            with rvisor.Client(api_url, api_key=tenant.api_key) as tenant_client:
                created_ok = False
                deleted_ok = False
                created_tid = tenant.tenant_id
                body_exc: BaseException | None = None
                try:
                    try:
                        created = tenant_client.create_function(
                            fn_name,
                            queue_id,
                            spec_digest=effective_spec,
                            tier="spot",
                            cpu_millis=500,
                            memory_mib=256,
                            target_concurrency=2,
                            max_concurrency=4,
                            min_replicas=0,
                            max_replicas=4,
                        )
                    except rvisor.NotFoundError as exc:
                        raise UnsupportedOperationError(
                            501,
                            f"control plane does not implement /v1/functions (HTTP 404: {exc.message})",
                        ) from exc
                    created_ok = True
                    created_tid = created.tenant_id
                    if (
                        created.tenant_id != tid
                        or created.revision != 1
                        or created.max_concurrency != 4
                        or created.next_revision != 2
                    ):
                        raise AssertionError(
                            f"unexpected created function revision fields: {created}"
                        )

                    now_ms = int(time.time() * 1000)
                    up_sample = FunctionQueueSample(
                        queued=2,
                        in_flight=0,
                        oldest_queued_age_ms=50,
                        sampled_at_unix_ms=now_ms,
                    )
                    try:
                        scaled_up = admin_client.scale_internal_function(
                            created.tenant_id,
                            fn_name,
                            created.revision,
                            1,
                            up_sample,
                        )
                    except rvisor.ApiError as exc:
                        if exc.status in (403, 404, 503):
                            raise UnsupportedOperationError(
                                501,
                                f"/v1/internal/functions/scale unavailable (HTTP {exc.status}: {exc.message})",
                            ) from exc
                        raise
                    if scaled_up.revision != 1 or scaled_up.desired != 1:
                        raise AssertionError(f"unexpected scale-up response: {scaled_up}")

                    deadline = time.monotonic() + 30.0
                    ready_rev = None
                    last_status = None
                    while time.monotonic() < deadline:
                        last_status = tenant_client.get_function_status(fn_name)
                        rev_matches = [r for r in last_status.revisions if r.revision == 1]
                        if rev_matches and rev_matches[0].ready == 1:
                            ready_rev = rev_matches[0]
                            break
                        time.sleep(0.1)
                    if ready_rev is None:
                        raise AssertionError(
                            f"function {fn_name} rev 1 did not reach ready=1 within 30s; last={last_status}"
                        )
                    if (
                        not ready_rev.current
                        or ready_rev.sample is None
                        or ready_rev.sample.queued != 2
                    ):
                        raise AssertionError(
                            f"unexpected revision status after scale-up: {ready_rev}"
                        )

                    # Patch with wrong expected_revision must raise RevisionConflictError carrying next_revision=2.
                    try:
                        tenant_client.update_function(
                            fn_name,
                            spec_digest=effective_spec,
                            queue_object_id=alt_queue_id,
                            expected_revision=99,
                        )
                    except RevisionConflictError as exc:
                        if exc.status != 409 or exc.next_revision != 2:
                            raise AssertionError(
                                f"unexpected RevisionConflictError: status={exc.status}, next={exc.next_revision}"
                            ) from exc
                    else:
                        raise AssertionError(
                            "expected RevisionConflictError for wrong expected_revision=99"
                        )

                    down_sample = FunctionQueueSample(
                        queued=0,
                        in_flight=0,
                        oldest_queued_age_ms=0,
                        sampled_at_unix_ms=int(time.time() * 1000),
                    )
                    scaled_down = admin_client.scale_internal_function(
                        created.tenant_id,
                        fn_name,
                        created.revision,
                        0,
                        down_sample,
                    )
                    if scaled_down.desired != 0:
                        raise AssertionError(f"unexpected scale-down response: {scaled_down}")

                    deadline = time.monotonic() + 30.0
                    zero_rev = None
                    while time.monotonic() < deadline:
                        last_status = tenant_client.get_function_status(fn_name)
                        rev_matches = [r for r in last_status.revisions if r.revision == 1]
                        if (
                            rev_matches
                            and rev_matches[0].desired == 0
                            and rev_matches[0].starting == 0
                            and rev_matches[0].ready == 0
                            and rev_matches[0].stopping == 0
                        ):
                            zero_rev = rev_matches[0]
                            break
                        time.sleep(0.1)
                    if zero_rev is None:
                        raise AssertionError(
                            f"function {fn_name} rev 1 did not drain to 0 within 30s; last={last_status}"
                        )

                    deleted = tenant_client.delete_function(fn_name)
                    deleted_ok = True
                    if not deleted.deleted or deleted.name != fn_name:
                        raise AssertionError(f"unexpected delete_function response: {deleted}")

                    try:
                        tenant_client.get_function(fn_name)
                    except rvisor.NotFoundError:
                        pass
                    else:
                        raise AssertionError(f"deleted function {fn_name} still resolved on GET")

                    return (
                        f"tenant={tid}, name={fn_name}, scale=0->1(ready)->0, conflict_next=2, delete+404=ok"
                    )
                except BaseException as exc:
                    body_exc = exc
                    raise
                finally:
                    if created_ok and not deleted_ok:
                        try:
                            admin_client.scale_internal_function(
                                created_tid,
                                fn_name,
                                1,
                                0,
                                FunctionQueueSample(
                                    queued=0,
                                    in_flight=0,
                                    oldest_queued_age_ms=0,
                                    sampled_at_unix_ms=int(time.time() * 1000),
                                ),
                            )
                        except rvisor.RvisorError:
                            pass
                        cleanup_deadline = time.monotonic() + fn_cleanup_timeout
                        last_del_err: Exception | None = None
                        while True:
                            try:
                                tenant_client.delete_function(fn_name)
                                deleted_ok = True
                                break
                            except rvisor.NotFoundError:
                                deleted_ok = True
                                break
                            except rvisor.RvisorError as exc:
                                last_del_err = exc
                                remaining = cleanup_deadline - time.monotonic()
                                if remaining <= 0:
                                    break
                                time.sleep(min(0.25, remaining))
                        if not deleted_ok:
                            detail = (
                                f"cleanup leaked function pool {fn_name} after "
                                f"{fn_cleanup_timeout:g}s: {last_del_err}"
                            )
                            if body_exc is not None:
                                detail = f"{body_exc}; {detail}"
                            raise AssertionError(detail) from body_exc

    def case_cron_triggers_control_plane_crud() -> str:
        cron_name = f"e2e-cron-{tag}"
        target_fn = f"e2e-fn-target-{tag}"
        with AdminClient() as client:
            created_ok = False
            deleted_ok = False
            try:
                try:
                    created = client.create_cron_trigger(
                        cron_name,
                        "*/5 * * * *",
                        target_function=target_fn,
                        at_least_once=True,
                        cancel_existing_run=False,
                        enabled=True,
                    )
                except rvisor.NotFoundError as exc:
                    raise UnsupportedOperationError(
                        501,
                        f"control plane does not implement /v1/triggers/cron (HTTP 404: {exc.message})",
                    ) from exc
                created_ok = True
                if (
                    created.name != cron_name
                    or created.expr != "*/5 * * * *"
                    or created.target_function != target_fn
                    or not created.enabled
                    or created.next_firing_unix_sec is None
                    or created.schedule_id <= 0
                ):
                    raise AssertionError(f"unexpected created cron trigger: {created}")

                fetched = client.get_cron_trigger(cron_name)
                if fetched != created:
                    raise AssertionError(f"get_cron_trigger mismatch: {fetched} != {created}")

                listed = client.list_cron_triggers()
                if cron_name not in {t.name for t in listed.triggers}:
                    raise AssertionError(f"{cron_name} missing from GET /v1/triggers/cron")

                paused = client.update_cron_trigger(cron_name, enabled=False)
                if paused.enabled is not False or paused.next_firing_unix_sec is not None:
                    raise AssertionError(f"expected paused cron trigger, got: {paused}")

                resumed = client.update_cron_trigger(
                    cron_name,
                    enabled=True,
                    expr="*/10 * * * *",
                )
                if (
                    resumed.enabled is not True
                    or resumed.expr != "*/10 * * * *"
                    or resumed.next_firing_unix_sec is None
                ):
                    raise AssertionError(f"expected resumed cron trigger, got: {resumed}")

                internal_note = "internal=skipped(non-admin)"
                try:
                    internal = client.list_internal_cron_triggers()
                except rvisor.ApiError as exc:
                    if exc.status != 403:
                        raise
                else:
                    if cron_name not in {t.name for t in internal.triggers}:
                        raise AssertionError(
                            f"{cron_name} missing from GET /v1/internal/triggers/cron"
                        )
                    internal_note = "internal=ok"

                deleted = client.delete_cron_trigger(cron_name)
                deleted_ok = True
                if not deleted.deleted or deleted.name != cron_name:
                    raise AssertionError(f"unexpected delete_cron_trigger response: {deleted}")

                try:
                    client.get_cron_trigger(cron_name)
                except rvisor.ApiError as exc:
                    if exc.status != 404:
                        raise AssertionError(
                            f"expected 404 after delete_cron_trigger, got {exc.status}"
                        )
                else:
                    raise AssertionError(f"deleted cron trigger {cron_name} still resolved on GET")

                return (
                    f"name={cron_name}, schedule_id={created.schedule_id}, "
                    f"pause+resume=ok, {internal_note}, delete+404=ok"
                )
            finally:
                if created_ok and not deleted_ok:
                    try:
                        client.delete_cron_trigger(cron_name)
                    except rvisor.RvisorError:
                        pass

    def case_version_endpoint_and_binary_version_header() -> str:
        status, headers, body = _http_request(api_url, "GET", "/v1/version")
        if status == 404:
            raise UnsupportedOperationError(
                501,
                "control plane does not implement /v1/version (HTTP 404)",
            )
        if status != 200:
            raise AssertionError(f"GET /v1/version expected 200, got {status}: {body}")
        hdr_ver = headers.get("x-rvisor-binary-version")
        if hdr_ver != _BINARY_VERSION:
            raise AssertionError(
                f"X-Rvisor-Binary-Version header mismatch: expected {_BINARY_VERSION!r}, got {hdr_ver!r}"
            )
        data = json.loads(body)
        if data.get("binary_version") != 1:
            raise AssertionError(f"/v1/version binary_version expected 1, got {data!r}")
        tag_val = data.get("binary_version_tag") or data.get("version_tag")
        if tag_val != _BINARY_VERSION:
            raise AssertionError(f"/v1/version tag expected {_BINARY_VERSION!r}, got {data!r}")

        hz_status, hz_headers, _ = _http_request(api_url, "GET", "/healthz", accept="text/plain")
        if hz_status != 200 or hz_headers.get("x-rvisor-binary-version") != _BINARY_VERSION:
            raise AssertionError(
                f"GET /healthz header check failed: status={hz_status}, hdr={hz_headers.get('x-rvisor-binary-version')!r}"
            )
        return f"version=1, tag={tag_val}, header={hdr_ver}"

    def case_sandbox_constraints_and_attach_ticket() -> str:
        api_key = resolve_api_key()
        host_arch = "aarch64" if platform.machine().lower() in ("arm64", "aarch64") else "x86_64"
        create_payload: dict[str, Any] = {
            "request_id": secrets.token_hex(16),
            "arch": host_arch,
            "os": "linux",
            "region": "us-west",
            "vcpus": 0.25,
            "vcpus_limit": 0.5,
            "ram_mib": 256,
            "ram_mib_limit": 512,
            "disk_mib": 10240,
            "sensitive": False,
        }
        status, headers, body = _http_request(
            api_url,
            "POST",
            "/v1/sandboxes",
            api_key=api_key,
            json_body=create_payload,
        )
        if status == 404:
            raise UnsupportedOperationError(
                501,
                "control plane does not implement POST /v1/sandboxes (HTTP 404)",
            )
        if status not in (200, 201):
            raise AssertionError(
                f"POST /v1/sandboxes with #794 constraints expected 201, got {status}: {body}"
            )
        created = json.loads(body)
        job_id = created.get("job_id")
        if not isinstance(job_id, str) or not job_id:
            raise AssertionError(f"POST /v1/sandboxes missing job_id: {created!r}")

        try:
            # Wait briefly for placement so attach-ticket hits a placed/running sandbox when workers exist.
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                g_status, _, g_body = _http_request(
                    api_url, "GET", f"/v1/sandboxes/{job_id}", api_key=api_key
                )
                if g_status == 200:
                    g_data = json.loads(g_body)
                    if g_data.get("state") in ("placed", "running", "ready", "exited", "stopped"):
                        break
                time.sleep(0.05)

            t_status, _, t_body = _http_request(
                api_url,
                "POST",
                f"/v1/sandboxes/{job_id}/attach-ticket",
                api_key=api_key,
                json_body={"kind": "pty"},
            )
            if t_status == 404:
                raise UnsupportedOperationError(
                    501,
                    "control plane does not implement POST /v1/sandboxes/<id>/attach-ticket (HTTP 404)",
                )
            if t_status == 200:
                ticket_data = json.loads(t_body)
                for req_key in (
                    "ticket",
                    "target_addr",
                    "target_kind",
                    "session_id",
                    "expires_at_unix_ms",
                    "fallback_attach_url",
                ):
                    if req_key not in ticket_data or not ticket_data[req_key]:
                        raise AssertionError(
                            f"attach-ticket 200 response missing {req_key!r}: {ticket_data!r}"
                        )
                if len(str(ticket_data["session_id"])) != 32:
                    raise AssertionError(f"unexpected attach-ticket session_id: {ticket_data!r}")
                if ticket_data["target_kind"] not in ("worker", "edge"):
                    raise AssertionError(f"unexpected attach-ticket target_kind: {ticket_data!r}")
                ticket_note = f"attach_ticket=200({ticket_data['target_kind']})"
            elif t_status == 501:
                err_data = json.loads(t_body)
                if err_data.get("error") != "attach_tickets_disabled":
                    raise AssertionError(f"unexpected 501 from attach-ticket: {err_data!r}")
                ticket_note = "attach_ticket=501(attach_tickets_disabled)"
            elif t_status == 409:
                err_data = json.loads(t_body)
                if err_data.get("error") != "not_running":
                    raise AssertionError(f"unexpected 409 from attach-ticket: {err_data!r}")
                ticket_note = "attach_ticket=409(not_running)"
            else:
                raise AssertionError(
                    f"POST /v1/sandboxes/{job_id}/attach-ticket expected 200, 409, or 501, got {t_status}: {t_body}"
                )
        finally:
            try:
                _http_request(
                    api_url,
                    "POST",
                    f"/v1/sandboxes/{job_id}/terminate",
                    api_key=api_key,
                    json_body={"grace_ms": 1000},
                )
            except Exception:
                pass
        hdr_ver = headers.get("x-rvisor-binary-version", "n/a")
        return f"job_id={job_id}, arch={host_arch}, {ticket_note}, header={hdr_ver}"


    def case_workflows_control_plane_crud_and_run() -> str:
        wf_name = f"e2e-wf-{tag}"
        with AdminClient() as client:
            created_ok = False
            deleted_ok = False
            try:
                try:
                    created = client.create_workflow(
                        wf_name,
                        description="e2e phase2 workflow",
                        steps=["prepare", "finish"],
                        max_retries=2,
                        timeout_ms=30_000,
                        enabled=True,
                    )
                except rvisor.NotFoundError as exc:
                    raise UnsupportedOperationError(
                        501,
                        f"control plane does not implement /v1/workflows (HTTP 404: {exc.message})",
                    ) from exc
                created_ok = True
                if created.name != wf_name or list(created.steps) != ["prepare", "finish"]:
                    raise AssertionError(f"unexpected created workflow: {created}")

                fetched = client.get_workflow(wf_name)
                if fetched.name != wf_name:
                    raise AssertionError(f"get_workflow mismatch: {fetched}")

                listed = client.list_workflows()
                if wf_name not in {w.name for w in listed.workflows}:
                    raise AssertionError(f"{wf_name} missing from GET /v1/workflows")

                patched = client.patch_workflow(
                    wf_name,
                    description="e2e phase2 workflow updated",
                    max_retries=3,
                )
                if patched.max_retries != 3:
                    raise AssertionError(f"patch_workflow mismatch: {patched}")

                idem_key = f"e2e-idem-{tag}"
                run = client.start_workflow_run(wf_name, idempotency_key=idem_key)
                run_dup = client.start_workflow_run(wf_name, idempotency_key=idem_key)
                if run.run_id != run_dup.run_id:
                    raise AssertionError(
                        f"start_workflow_run idempotency mismatch: {run.run_id} != {run_dup.run_id}"
                    )

                step_resp = client.record_workflow_step(
                    wf_name,
                    run.run_id,
                    "prepare",
                    status="succeeded",
                    output_digest="b" * 64,
                    complete_run="succeeded",
                )
                if step_resp.run_status.value != "succeeded":
                    raise AssertionError(f"unexpected workflow run status after step: {step_resp}")

                got_run = client.get_workflow_run(wf_name, run.run_id)
                if got_run.run_id != run.run_id or got_run.status.value != "succeeded":
                    raise AssertionError(f"get_workflow_run mismatch: {got_run}")

                runs = client.list_workflow_runs(wf_name)
                if run.run_id not in {r.run_id for r in runs.runs}:
                    raise AssertionError(f"{run.run_id} missing from list_workflow_runs")

                del_resp = client.delete_workflow(wf_name)
                if not del_resp.deleted:
                    raise AssertionError(f"delete_workflow returned deleted=False: {del_resp}")
                deleted_ok = True
                return f"name={wf_name}, run_id={run.run_id}, idem+step+delete=ok"
            finally:
                if created_ok and not deleted_ok:
                    try:
                        client.delete_workflow(wf_name)
                    except rvisor.RvisorError:
                        pass

    def case_bare_runtime_admin_only_enforcement() -> str:
        tid = 40000 + secrets.randbelow(50000)
        with AdminClient() as client:
            try:
                tenant = client.create_tenant(
                    tid,
                    name=f"e2e-bare-check-{tag}",
                    issue_key=True,
                )
            except (rvisor.NotFoundError, UnsupportedOperationError) as exc:
                raise UnsupportedOperationError(
                    501,
                    f"control plane does not implement /v1/tenants for bare-runtime check: {exc}",
                ) from exc

        status, headers, body = _http_request(
            api_url,
            "POST",
            "/v1/sandboxes",
            api_key=tenant.api_key,
            json_body={"request_id": secrets.token_hex(16), "runtime": "bare"},
        )
        if status in (200, 201) and not resolve_api_key() and "x-rvisor-binary-version" not in headers:
            try:
                created_id = json.loads(body).get("job_id")
                if created_id:
                    _http_request(
                        api_url,
                        "POST",
                        f"/v1/sandboxes/{created_id}/terminate",
                        json_body={"grace_ms": 1000},
                    )
            except Exception:
                pass
            raise UnsupportedOperationError(
                501,
                "unauthenticated mock server does not enforce bare-runtime restriction",
            )
        if status != 403:
            raise AssertionError(
                f"non-admin POST /v1/sandboxes runtime='bare' expected 403, got {status}: {body}"
            )
        data = json.loads(body)
        if data.get("error") != "forbidden_runtime":
            raise AssertionError(f"expected error='forbidden_runtime', got {data!r}")
        return f"tenant_id={tenant.tenant_id}, non_admin_bare=403(forbidden_runtime)"

    def case_snapshot_delete_endpoint_not_found_and_validation() -> str:
        missing_digest = "fe" * 32
        with rvisor.Client.from_env() as client:
            try:
                client.delete_snapshot("not-a-digest")
            except ValueError:
                pass
            else:
                raise AssertionError("invalid digest should fail client-side validation")

            try:
                client.delete_snapshot(missing_digest)
            except rvisor.NotFoundError as exc:
                if exc.status == 404 and exc.code == "not_found":
                    raise UnsupportedOperationError(
                        501,
                        f"control plane does not implement DELETE /v1/snapshots/<hex64>: {exc}",
                    ) from exc
                if exc.status != 404 or exc.code != "snapshot_not_found":
                    raise AssertionError(
                        f"DELETE /v1/snapshots/<missing> expected 404/snapshot_not_found, got {exc.status}/{exc.code}"
                    ) from exc
            else:
                raise AssertionError("DELETE /v1/snapshots/<missing> unexpectedly succeeded")
        return f"missing={missing_digest[:12]}... -> 404(snapshot_not_found), bad_digest=ValueError"

    def case_tunnel_get_or_create_stop_and_rotate() -> str:
        port = 8080
        public_port = 8081
        with rvisor.Client.from_env() as client:
            try:
                sb_info = client.create_sandbox(request_id=secrets.token_hex(16))
            except (rvisor.NotFoundError, UnsupportedOperationError) as exc:
                raise UnsupportedOperationError(
                    501,
                    f"control plane does not implement POST /v1/sandboxes: {exc}",
                ) from exc

            sb = rvisor.Sandbox(client=client, _info=sb_info, _track=False)
            tunnel_created = False
            tunnel_stopped = False
            public_tunnel_created = False
            public_tunnel_stopped = False
            try:
                try:
                    t1 = sb.tunnel(port)
                except rvisor.ApiError as exc:
                    if exc.status in (404, 405):
                        raise UnsupportedOperationError(
                            501,
                            "control plane does not implement /v1/sandboxes/<id>/tunnels",
                        ) from exc
                    raise
                tunnel_created = True

                # Get-or-create with the same exposure returns the same tunnel.
                t2 = sb.tunnel(port)
                if (
                    t2.tunnel_id != t1.tunnel_id
                    or t2.url != t1.url
                    or t2.token != t1.token
                    or t2.generation != 1
                ):
                    raise AssertionError(
                        f"get-or-create mismatch: t1={t1!r} vs t2={t2!r}"
                    )

                # List includes the live tunnel.
                listed = sb.tunnels()
                if t1.tunnel_id not in {t.tunnel_id for t in listed}:
                    raise AssertionError(
                        f"tunnel {t1.tunnel_id} missing from sb.tunnels(): {listed!r}"
                    )

                # Conflicting exposure raises TunnelConflictError with current and changes nothing.
                try:
                    sb.tunnel(port, public=True)
                except TunnelConflictError as exc:
                    if (
                        exc.current.tunnel_id != t1.tunnel_id
                        or exc.current.auth.value != "token"
                    ):
                        raise AssertionError(
                            f"unexpected TunnelConflictError.current: {exc.current!r}"
                        ) from exc
                else:
                    raise AssertionError(
                        "expected TunnelConflictError on conflicting exposure"
                    )

                # Rotate advances generation to 2 and another holder picks it up via refresh().
                old_token = t1.token
                t1.rotate()
                if t1.generation != 2 or not t1.token or t1.token == old_token:
                    raise AssertionError(
                        f"rotate did not advance generation/token: {t1!r}"
                    )
                t2.refresh()
                if t2.generation != 2 or t2.token != t1.token:
                    raise AssertionError(
                        f"refresh did not pick up rotated token: {t2!r}"
                    )

                # Rotating from a mismatched generation raises TunnelGenerationConflictError with current.
                try:
                    client.rotate_tunnel(sb.id, port, t1.tunnel_id, 99)
                except TunnelGenerationConflictError as exc:
                    if (
                        exc.current.tunnel_id != t1.tunnel_id
                        or exc.current.generation != 2
                    ):
                        raise AssertionError(
                            f"unexpected TunnelGenerationConflictError.current: {exc.current!r}"
                        ) from exc
                else:
                    raise AssertionError(
                        "expected TunnelGenerationConflictError on mismatched generation rotate"
                    )

                # Rotating a public tunnel raises TunnelNotTokenAuthError.
                pub_t = sb.tunnel(public_port, public=True)
                public_tunnel_created = True
                try:
                    pub_t.rotate()
                except TunnelNotTokenAuthError:
                    pass
                else:
                    raise AssertionError(
                        "expected TunnelNotTokenAuthError when rotating a public tunnel"
                    )
                if not pub_t.stop():
                    raise AssertionError(f"expected pub_t.stop() == True for {pub_t!r}")
                public_tunnel_stopped = True

                # Stop removes the tunnel; stale handle stop() is False and refresh() raises TunnelGoneError.
                if not t1.stop():
                    raise AssertionError(f"expected t1.stop() == True for {t1!r}")
                tunnel_stopped = True
                if t2.stop():
                    raise AssertionError(f"expected stale t2.stop() == False for {t2!r}")
                try:
                    t2.refresh()
                except TunnelGoneError:
                    pass
                else:
                    raise AssertionError(
                        "expected stale t2.refresh() to raise TunnelGoneError"
                    )

                remaining = sb.tunnels()
                if remaining:
                    raise AssertionError(
                        f"expected empty tunnel list after stop, got {remaining!r}"
                    )
                return (
                    f"job_id={sb.id}, tunnel_id={t1.tunnel_id}, "
                    f"get_or_create+conflict+rotate+refresh+stop=ok"
                )
            finally:
                cleanup_errors: list[str] = []
                for created, stopped, p in (
                    (tunnel_created, tunnel_stopped, port),
                    (public_tunnel_created, public_tunnel_stopped, public_port),
                ):
                    if created and not stopped:
                        try:
                            sb.untunnel(p)
                        except rvisor.ApiError as exc:
                            if exc.status not in (404, 405, 501):
                                cleanup_errors.append(f"untunnel({p}): {exc}")
                        except Exception as exc:
                            cleanup_errors.append(f"untunnel({p}): {exc}")
                try:
                    sb.terminate(grace_ms=1000)
                except rvisor.NotFoundError:
                    pass
                except Exception as exc:
                    cleanup_errors.append(f"terminate({sb.id}): {exc}")
                if cleanup_errors and sys.exc_info()[0] is None:
                    raise AssertionError(
                        "tunnel e2e cleanup failed: " + "; ".join(cleanup_errors)
                    )


    for name, fn in [
        ("version_endpoint_and_binary_version_header", case_version_endpoint_and_binary_version_header),
        ("sandbox_constraints_and_attach_ticket", case_sandbox_constraints_and_attach_ticket),
        ("workflows_control_plane_crud_and_run", case_workflows_control_plane_crud_and_run),
        ("bare_runtime_admin_only_enforcement", case_bare_runtime_admin_only_enforcement),
        ("snapshot_delete_endpoint_not_found_and_validation", case_snapshot_delete_endpoint_not_found_and_validation),
        ("functions_control_plane_crud", case_functions_control_plane_crud),
        ("function_revisions_scale_status_and_conflict", case_function_revisions_scale_status_and_conflict),
        ("cron_triggers_control_plane_crud", case_cron_triggers_control_plane_crud),
        ("tunnel_get_or_create_stop_and_rotate", case_tunnel_get_or_create_stop_and_rotate),
    ]:
        results.append(_run_case("compute", name, fn, strict=strict))
    return results
