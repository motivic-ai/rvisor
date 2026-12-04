"""M5 tier: multi-tenant aliases, tenant keys, admin boundaries, and custom ingress domains."""

from __future__ import annotations

import os
import secrets

from harness import CaseResult, _http_request, _run_case, resolve_api_key, resolve_api_url, rvisor

def run_m5_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []
    suffix = secrets.token_hex(4)

    def case_aliases_crud() -> str:
        alias = f"e2e-alias-{suffix}"
        with rvisor.admin.AdminClient() as adm, rvisor.Sandbox(tier="on-demand") as sb:
            bound = sb.bind_alias(alias)
            if bound.alias != alias or bound.job_id != sb.id:
                raise AssertionError(f"unexpected alias binding: {bound}")
            fetched = adm.get_alias(alias)
            if fetched.job_id != sb.id:
                raise AssertionError(f"get_alias mismatch: {fetched.job_id} != {sb.id}")
            listed = adm.list_aliases()
            if alias not in {a.alias for a in listed.aliases}:
                raise AssertionError(f"{alias} missing from GET /v1/aliases")
            deleted = adm.delete_alias(alias)
            if not deleted.deleted:
                raise AssertionError(f"expected deleted=True, got {deleted}")
            try:
                adm.get_alias(alias)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError(f"deleted alias {alias} still resolved")
            return f"alias={alias} -> {sb.id} (set/get/list/delete ok)"

    def case_tenants_keys_and_quotas() -> str:
        tid = 40000 + secrets.randbelow(50000)
        with rvisor.admin.AdminClient() as adm:
            created = adm.create_tenant(tid, name=f"e2e-{tid}", issue_key=True)
            if created.tenant_id != tid or not created.api_key:
                raise AssertionError(f"unexpected created tenant: {created}")
            if tid not in {t.tenant_id for t in adm.list_tenants()}:
                raise AssertionError(f"tenant {tid} missing from GET /v1/tenants")
            issued = adm.issue_tenant_key(tid, label="e2e")
            if not issued.api_key or issued.label != "e2e":
                raise AssertionError(f"unexpected issued key: {issued}")
            keys = adm.list_tenant_keys(tid)
            if len(keys) < 2:
                raise AssertionError(f"expected >= 2 keys for tenant {tid}, got {len(keys)}")
            detail = adm.get_tenant(tid)
            if len(detail.keys) < 2:
                raise AssertionError(f"tenant detail keys mismatch: {detail.keys}")
            quotas = adm.get_tenant_quotas(tid)
            if quotas.tenant_id != tid or quotas.shard_count < 1:
                raise AssertionError(f"unexpected tenant quotas: {quotas}")
        auth_note = ""
        if os.environ.get("RVISOR_API_KEY"):
            api_url = resolve_api_url()
            # Unauthenticated caller must fail-closed with HTTP 401 on /v1/aliases.
            with rvisor.admin.AdminClient(api_url, api_key="") as unauth:
                try:
                    unauth.list_aliases()
                except rvisor.ApiError as exc:
                    if exc.status != 401:
                        raise AssertionError(f"expected HTTP 401 without key, got {exc.status}")
                else:
                    raise AssertionError("expected HTTP 401 without key on /v1/aliases")
            # Issued tenant API key can query its own quotas & aliases, but cannot create tenants (403).
            with rvisor.admin.AdminClient(api_url, api_key=created.api_key) as tclient:
                tq = tclient.get_tenant_quotas(tid)
                if tq.tenant_id != tid:
                    raise AssertionError(f"tenant-auth quotas mismatch: {tq}")
                tclient.list_aliases()
                try:
                    tclient.create_tenant(tid + 1, name="forbidden")
                except rvisor.ApiError as exc:
                    if exc.status != 403:
                        raise AssertionError(f"expected HTTP 403 on tenant create_tenant, got {exc.status}")
                else:
                    raise AssertionError("expected HTTP 403 when tenant key calls POST /v1/tenants")
            auth_note = ", fail_closed_401+tenant_key+403_ok"
        return f"tenant={tid} keys={len(keys)} shards={quotas.shard_count}{auth_note}"

    def case_ingress_domains_and_routes() -> str:
        host = f"e2e-{suffix}.example.com"
        with rvisor.admin.AdminClient() as adm, rvisor.Sandbox(tier="on-demand") as sb:
            dom = adm.register_ingress_domain(host)
            if dom.ownership_state != "pending_ownership" or not dom.txt_token:
                raise AssertionError(f"unexpected pending domain: {dom}")
            fetched_dom = adm.get_ingress_domain(host)
            if fetched_dom.txt_token != dom.txt_token:
                raise AssertionError("custom domain txt_token mismatch on GET")
            verified = adm.verify_ingress_domain(host, dom.txt_token)
            if verified.ownership_state != "verified":
                raise AssertionError(f"expected verified domain, got {verified}")
            route = adm.upsert_ingress_route(host, job_id=sb.id, port=8080)
            if route.job_id != sb.id or route.port != 8080:
                raise AssertionError(f"unexpected ingress route: {route}")
            lookup = adm.lookup_ingress(host)
            if not lookup.routable or lookup.job_id != sb.id or lookup.port != 8080:
                raise AssertionError(f"unexpected ingress lookup: {lookup}")
            deleted = adm.delete_ingress_route(host)
            if not deleted.deleted:
                raise AssertionError(f"expected deleted=True for route, got {deleted}")
            revoked = adm.revoke_ingress_domain(host)
            if revoked.ownership_state != "revoked":
                raise AssertionError(f"expected revoked domain, got {revoked}")
            return f"host={host} -> {sb.id}:8080 (register/verify/route/lookup/delete/revoke ok)"

    for name, fn in [
        ("aliases_crud", case_aliases_crud),
        ("tenants_keys_and_quotas", case_tenants_keys_and_quotas),
        ("ingress_domains_and_routes", case_ingress_domains_and_routes),
    ]:
        results.append(_run_case("m5", name, fn, strict=strict))
    return results


