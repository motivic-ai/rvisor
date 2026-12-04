"""Frontend tier: paginated `/v1/sandboxes`, public `/v1/quotas`, and internal `/internal/v1/workers`."""

from __future__ import annotations

from harness import CaseResult, _run_case, rvisor


def run_frontend_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []

    def case_sandboxes_and_detail() -> str:
        with rvisor.Client() as client, rvisor.Sandbox(
            tier="on-demand",
            vcpus=0.5,
            ram_mib=256,
        ) as sb:
            listing = client.list_sandboxes()
            if listing.summary is None or listing.summary.total < 1:
                raise AssertionError(f"unexpected summary: {listing.summary!r}")
            if sb.id not in {item.id for item in listing.sandboxes}:
                raise AssertionError(f"{sb.id} missing from GET /v1/sandboxes")

            detail = client.get_sandbox(sb.id)
            if detail.id != sb.id:
                raise AssertionError(f"detail job_id mismatch: {detail.id} != {sb.id}")
            return f"total={listing.summary.total}, detail={detail.id}"

    def case_workers_and_quotas() -> str:
        with rvisor.admin.AdminClient() as admin_client:
            workers = admin_client.list_workers()
            q = admin_client.quotas()
            if not q.workspace_id.startswith("ws-"):
                raise AssertionError(f"unexpected workspace_id in public quotas: {q}")
            return f"workers={len(workers)}, workspace={q.workspace_id}"

    def case_frontend_routes_removed() -> str:
        with rvisor.Client() as client:
            try:
                client._request("GET", "/v1/frontend/sandboxes")
            except rvisor.NotFoundError:
                return "GET /v1/frontend/sandboxes removed (HTTP 404)"
        raise AssertionError("expected HTTP 404 on removed GET /v1/frontend/sandboxes")

    for name, fn in [
        ("sandboxes_and_detail", case_sandboxes_and_detail),
        ("workers_and_quotas", case_workers_and_quotas),
        ("frontend_routes_removed", case_frontend_routes_removed),
    ]:
        results.append(_run_case("frontend", name, fn, strict=strict))
    return results


