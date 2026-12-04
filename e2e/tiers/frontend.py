"""Frontend tier: read-only /v1/frontend/* JSON display surface and 405 write rejection."""

from __future__ import annotations

import os
import secrets

from harness import CaseResult, _http_request, _run_case, resolve_api_key, resolve_api_url, rvisor

def run_frontend_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []

    def case_sandboxes_and_detail() -> str:
        with rvisor.admin.AdminClient() as admin_client, rvisor.Sandbox(
            tier="on-demand",
            cpu_millis=500,
            memory_mib=256,
        ) as sb:
            listing = admin_client.frontend_sandboxes()
            if listing.surface != "frontend_readonly_v1":
                raise AssertionError(f"unexpected surface: {listing.surface!r}")
            if listing.summary.total < 1 or listing.summary.shard_count < 1:
                raise AssertionError(f"unexpected summary: {listing.summary!r}")
            if sb.id not in {item.id for item in listing.sandboxes}:
                raise AssertionError(f"{sb.id} missing from GET /v1/frontend/sandboxes")

            detail = admin_client.frontend_sandbox(sb.id)
            if detail.surface != "frontend_readonly_v1":
                raise AssertionError(f"unexpected detail surface: {detail.surface!r}")
            if detail.sandbox.id != sb.id:
                raise AssertionError(f"detail job_id mismatch: {detail.sandbox.id} != {sb.id}")
            if detail.sandbox.tenant_id != 1:
                raise AssertionError(f"expected default tenant_id=1, got {detail.sandbox.tenant_id}")
            if detail.sandbox.cpu_millis != 500:
                raise AssertionError(f"expected cpu_millis=500, got {detail.sandbox.cpu_millis}")
            if detail.sandbox.memory_mib != 256:
                raise AssertionError(f"expected memory_mib=256, got {detail.sandbox.memory_mib}")
            return (
                f"surface={listing.surface}, total={listing.summary.total}, "
                f"shards={listing.summary.shard_count}, detail={detail.sandbox.id}"
            )

    def case_workers_and_quotas() -> str:
        with rvisor.admin.AdminClient() as admin_client:
            w = admin_client.frontend_workers()
            if w.surface != "frontend_readonly_v1":
                raise AssertionError(f"unexpected workers surface: {w.surface!r}")
            if w.summary.total != len(w.workers):
                raise AssertionError(f"workers summary.total={w.summary.total} != len={len(w.workers)}")

            q = admin_client.frontend_quotas()
            if q.surface != "frontend_readonly_v1":
                raise AssertionError(f"unexpected quotas surface: {q.surface!r}")
            for snap in q.quotas:
                if snap.shard_count < 1:
                    raise AssertionError(f"invalid shard_count in quota snapshot: {snap}")

            # Unknown tenant filter must return 404 NotFoundError.
            try:
                admin_client.frontend_quotas(tenant_id=999_999_999)
            except rvisor.NotFoundError as exc:
                if exc.status != 404:
                    raise AssertionError(f"expected 404 for unknown tenant_id, got {exc.status}")
            else:
                raise AssertionError("expected NotFoundError for nonexistent tenant_id=999999999")

            mode_note = f", mode={q.quotas[0].quota_mode}" if q.quotas else ""
            return (
                f"workers={w.summary.total} (ready={w.summary.ready}), "
                f"tenants={len(q.quotas)}{mode_note}, unknown_tenant=404"
            )

    def case_readonly_405_enforced() -> str:
        with rvisor.Client() as client:
            try:
                client._request("POST", "/v1/frontend/sandboxes", json_body={})
            except rvisor.ApiError as exc:
                if exc.status != 405:
                    raise AssertionError(f"expected HTTP 405 on POST /v1/frontend/sandboxes, got {exc.status}: {exc}")
                return "POST /v1/frontend/sandboxes rejected with HTTP 405"
        raise AssertionError("expected HTTP 405 on POST /v1/frontend/sandboxes, but request succeeded")

    for name, fn in [
        ("sandboxes_and_detail", case_sandboxes_and_detail),
        ("workers_and_quotas", case_workers_and_quotas),
        ("readonly_405_enforced", case_readonly_405_enforced),
    ]:
        results.append(_run_case("frontend", name, fn, strict=strict))
    return results


