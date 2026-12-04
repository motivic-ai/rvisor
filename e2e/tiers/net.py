"""Net tier: M6 ingress auth modes, service/workspace tokens, TLS certs, ACME HTTP-01, isolation."""

from __future__ import annotations

import os
import secrets
import time
from typing import Any

from harness import CaseResult, _http_request, _run_case, resolve_api_key, resolve_api_url, rvisor

def run_net_tier(*, strict: bool) -> list[CaseResult]:
    """M6 ingress auth_mode, service bearer tokens, TLS certs, ACME HTTP-01, and tenant isolation."""
    results: list[CaseResult] = []
    suffix = secrets.token_hex(4)

    def _upsert_replica_pool_route(
        client: rvisor.Client,
        hostname: str,
        service_id: str,
        *,
        auth_mode: str,
        tenant_id: int = 1,
    ) -> rvisor.IngressRouteRecord:
        payload: dict[str, Any] = {
            "hostname": hostname,
            "tenant_id": tenant_id,
            "exposure_mode": "shared_proxy",
            "target": {
                "kind": "replica_pool",
                "service_id": service_id,
                "tenant_id": tenant_id,
                "network_id": tenant_id,
                "replicas": [],
                "auth_mode": auth_mode,
            },
        }
        resp = client._request("POST", "/v1/ingress/routes", json_body=payload)
        parsed = client._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise AssertionError("expected JSON object from POST /v1/ingress/routes")
        return rvisor.IngressRouteRecord.from_dict(parsed)

    def case_ingress_route_auth_mode_and_lookup() -> str:
        pool_host = f"net-svc-{suffix}.apps.rvisor.local"
        job_host = f"net-job-{suffix}.apps.rvisor.local"
        svc_id = f"e2e-svc-{suffix}"
        created_hosts: list[str] = []
        with rvisor.connect() as client:
            try:
                # 1. Replica-pool route: auth_mode propagates through /v1/ingress/lookup.
                route = _upsert_replica_pool_route(
                    client, pool_host, svc_id, auth_mode=rvisor.ServiceAuthMode.BEARER_TOKEN.value
                )
                created_hosts.append(pool_host)
                if route.auth_mode != rvisor.ServiceAuthMode.BEARER_TOKEN:
                    raise AssertionError(f"expected bearer_token on route, got {route.auth_mode!r}")
                if route.service_id != svc_id:
                    raise AssertionError(f"expected service_id={svc_id!r}, got {route.service_id!r}")

                lookup = rvisor.ingress.lookup(pool_host)
                if not lookup.routable:
                    raise AssertionError(f"expected routable lookup for {pool_host}: {lookup}")
                if lookup.auth_mode != rvisor.ServiceAuthMode.BEARER_TOKEN:
                    raise AssertionError(f"expected bearer_token on lookup, got {lookup.auth_mode!r}")
                if lookup.service_id != svc_id:
                    raise AssertionError(f"expected lookup service_id={svc_id!r}, got {lookup.service_id!r}")

                # Toggle auth_mode -> public -> bearer_token and verify lookup tracks both transitions.
                route_pub = _upsert_replica_pool_route(
                    client, pool_host, svc_id, auth_mode=rvisor.ServiceAuthMode.PUBLIC.value
                )
                if route_pub.auth_mode != rvisor.ServiceAuthMode.PUBLIC:
                    raise AssertionError(f"expected public on updated route, got {route_pub.auth_mode!r}")
                lookup_pub = rvisor.ingress.lookup(pool_host)
                if lookup_pub.auth_mode != rvisor.ServiceAuthMode.PUBLIC:
                    raise AssertionError(f"expected public on lookup, got {lookup_pub.auth_mode!r}")

                _upsert_replica_pool_route(
                    client, pool_host, svc_id, auth_mode=rvisor.ServiceAuthMode.BEARER_TOKEN.value
                )
                lookup_back = rvisor.ingress.lookup(pool_host)
                if lookup_back.auth_mode != rvisor.ServiceAuthMode.BEARER_TOKEN:
                    raise AssertionError(
                        f"expected bearer_token after toggle back, got {lookup_back.auth_mode!r}"
                    )

                # 2. Single-job route via SDK helper with auth_mode toggled.
                with rvisor.Sandbox(tier=rvisor.JobTier.ON_DEMAND) as sb:
                    jroute = rvisor.ingress.upsert_route(
                        job_host,
                        job_id=sb.id,
                        port=8080,
                        auth_mode=rvisor.ServiceAuthMode.BEARER_TOKEN,
                    )
                    created_hosts.append(job_host)
                    if jroute.auth_mode != rvisor.ServiceAuthMode.BEARER_TOKEN:
                        raise AssertionError(
                            f"expected bearer_token on single_job route, got {jroute.auth_mode!r}"
                        )
                    jroute_pub = rvisor.ingress.upsert_route(
                        job_host,
                        job_id=sb.id,
                        port=8080,
                        auth_mode=rvisor.ServiceAuthMode.PUBLIC,
                    )
                    if jroute_pub.auth_mode != rvisor.ServiceAuthMode.PUBLIC:
                        raise AssertionError(
                            f"expected public on single_job route, got {jroute_pub.auth_mode!r}"
                        )
                    jlookup = rvisor.ingress.lookup(job_host)
                    if not jlookup.routable or jlookup.job_id != sb.id:
                        raise AssertionError(f"unexpected single_job lookup: {jlookup}")

                return (
                    f"pool={pool_host} (svc={svc_id}, bearer_token<->public lookup ok), "
                    f"single_job={job_host} ok"
                )
            finally:
                for host in created_hosts:
                    try:
                        rvisor.ingress.delete_route(host)
                    except rvisor.RvisorError:
                        pass

    def case_service_bearer_tokens_lifecycle() -> str:
        svc_id = f"e2e-tok-svc-{suffix}"
        pool_host = f"net-tok-{suffix}.apps.rvisor.local"
        route_created = False
        try:
            # 1. Workspace-scoped bearer token lifecycle (admin passes tenant_id=1).
            ws_issued = rvisor.tokens.issue_workspace_service_token(
                label=f"e2e-ws-{suffix}", tenant_id=1
            )
            if not ws_issued.token or not ws_issued.token_id or ws_issued.scope != "workspace":
                raise AssertionError(f"unexpected issued workspace token: {ws_issued}")
            if ws_issued.token in repr(ws_issued):
                raise AssertionError("IssuedServiceToken repr leaked plaintext token")

            ws_listed = rvisor.tokens.list_workspace_service_tokens(tenant_id=1)
            ws_ids = {t.token_id for t in ws_listed.tokens}
            if ws_issued.token_id not in ws_ids:
                raise AssertionError(f"{ws_issued.token_id} missing from workspace token list")
            if ws_issued.token in repr(ws_listed):
                raise AssertionError("workspace token list leaked plaintext secret")

            ws_revoked = rvisor.tokens.revoke_workspace_service_token(
                ws_issued.token_id, tenant_id=1
            )
            if not ws_revoked.revoked or ws_revoked.token_id != ws_issued.token_id:
                raise AssertionError(f"unexpected workspace token revoke response: {ws_revoked}")
            ws_after = {t.token_id for t in rvisor.tokens.list_workspace_service_tokens(tenant_id=1).tokens}
            if ws_issued.token_id in ws_after:
                raise AssertionError("revoked workspace token still listed")
            try:
                rvisor.tokens.revoke_workspace_service_token(ws_issued.token_id, tenant_id=1)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("second revoke of workspace token should return 404")

            # 2. Service-scoped bearer token lifecycle.
            # On real rvisor-infra-api, minting a service token requires a replica_pool route
            # naming that service_id. On SimServer, /v1/ingress/routes returns 501 while
            # /v1/services/<id>/tokens works directly.
            try:
                with rvisor.connect() as client:
                    _upsert_replica_pool_route(
                        client, pool_host, svc_id, auth_mode=rvisor.ServiceAuthMode.BEARER_TOKEN.value
                    )
                route_created = True
            except rvisor.UnsupportedOperationError:
                pass

            svc_issued = rvisor.tokens.issue_service_token(
                svc_id, label=f"e2e-svc-{suffix}", tenant_id=1
            )
            if (
                not svc_issued.token
                or not svc_issued.token_id
                or svc_issued.scope != "service"
                or svc_issued.service_id != svc_id
            ):
                raise AssertionError(f"unexpected issued service token: {svc_issued}")
            if svc_issued.token in repr(svc_issued):
                raise AssertionError("IssuedServiceToken repr leaked plaintext service token")

            svc_listed = rvisor.tokens.list_service_tokens(svc_id, tenant_id=1)
            if svc_issued.token_id not in {t.token_id for t in svc_listed.tokens}:
                raise AssertionError(f"{svc_issued.token_id} missing from service token list")
            if svc_issued.token in repr(svc_listed):
                raise AssertionError("service token list leaked plaintext secret")

            svc_revoked = rvisor.tokens.revoke_service_token(
                svc_id, svc_issued.token_id, tenant_id=1
            )
            if not svc_revoked.revoked or svc_revoked.token_id != svc_issued.token_id:
                raise AssertionError(f"unexpected service token revoke response: {svc_revoked}")
            svc_after = {
                t.token_id for t in rvisor.tokens.list_service_tokens(svc_id, tenant_id=1).tokens
            }
            if svc_issued.token_id in svc_after:
                raise AssertionError("revoked service token still listed")
            try:
                rvisor.tokens.revoke_service_token(svc_id, svc_issued.token_id, tenant_id=1)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("second revoke of service token should return 404")

            return (
                f"workspace_tok={ws_issued.token_id}, service_tok={svc_issued.token_id} "
                f"(svc={svc_id}, mint/list/redacted/revoke/404 ok)"
            )
        finally:
            if route_created:
                try:
                    rvisor.ingress.delete_route(pool_host)
                except rvisor.RvisorError:
                    pass

    def case_custom_domain_and_tls_certs_lifecycle() -> str:
        host = f"net-cert-{suffix}.example.com"
        cert_id = 700_000 + secrets.randbelow(200_000)
        wc_cert_id = cert_id + 1
        key_sentinel = f"E2E_SYNTHETIC_KEY_SENTINEL_{suffix}"
        cert_pem = f"-----BEGIN CERTIFICATE-----\nE2ESYNTHETICCERT{suffix}\n-----END CERTIFICATE-----\n"
        key_pem = f"-----BEGIN PRIVATE KEY-----\n{key_sentinel}\n-----END PRIVATE KEY-----\n"
        expires_ms = int(time.time() * 1000) + 86_400_000

        domain_registered = False
        try:
            try:
                dom = rvisor.ingress.register_domain(host)
                domain_registered = True
                if dom.ownership_state != "pending_ownership" or not dom.txt_token:
                    raise AssertionError(f"unexpected pending domain: {dom}")
                verified = rvisor.ingress.verify_domain(host, dom.txt_token)
                if verified.ownership_state != "verified":
                    raise AssertionError(f"expected verified domain, got {verified}")
            except rvisor.UnsupportedOperationError:
                # SimServer implements /v1/ingress/certs but returns 501 on /v1/ingress/domains.
                domain_registered = False

            meta = rvisor.ingress.store_cert(
                cert_id,
                cert_pem,
                key_pem,
                hostname=host if domain_registered else None,
                expires_at_unix_ms=expires_ms,
            )
            if meta.cert_id != cert_id or meta.is_wildcard:
                raise AssertionError(f"unexpected stored cert metadata: {meta}")
            if domain_registered and meta.hostname != host:
                raise AssertionError(f"expected cert hostname={host!r}, got {meta.hostname!r}")
            if key_sentinel in repr(meta) or key_sentinel in meta.cert_chain_pem:
                raise AssertionError("private key material leaked in store_cert response")

            listed = rvisor.ingress.list_certs()
            if cert_id not in {c.cert_id for c in listed.certificates}:
                raise AssertionError(f"cert_id={cert_id} missing from list_certs()")
            if key_sentinel in repr(listed):
                raise AssertionError("private key material leaked in list_certs response")

            got = rvisor.ingress.get_cert(cert_id)
            if got.cert_id != cert_id or got.cert_chain_pem != cert_pem:
                raise AssertionError(f"get_cert mismatch: {got}")
            if key_sentinel in repr(got):
                raise AssertionError("private key material leaked in get_cert response")

            # Verify raw wire JSON never leaks private key bytes.
            with rvisor.connect() as raw_client:
                raw_resp = raw_client._request("GET", f"/v1/ingress/certs/{cert_id}")
            raw_text = raw_resp.body.decode("utf-8", errors="replace")
            if key_sentinel in raw_text:
                raise AssertionError("private key material leaked in raw GET /v1/ingress/certs JSON")

            # Platform wildcard cert stored under tenant_id=0 and queryable via tenant_id=0.
            wc_meta = rvisor.ingress.store_cert(
                wc_cert_id,
                cert_pem,
                key_pem,
                is_wildcard=True,
                expires_at_unix_ms=expires_ms,
            )
            if wc_meta.cert_id != wc_cert_id or wc_meta.tenant_id != 0 or not wc_meta.is_wildcard:
                raise AssertionError(f"unexpected wildcard cert metadata: {wc_meta}")
            wc_got = rvisor.ingress.get_cert(wc_cert_id, tenant_id=0)
            if wc_got.cert_id != wc_cert_id or not wc_got.is_wildcard:
                raise AssertionError(f"wildcard get_cert mismatch: {wc_got}")

            # Nonexistent cert returns 404.
            try:
                rvisor.ingress.get_cert(cert_id + 99_999)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("expected 404 NotFoundError for missing cert_id")

            dom_note = f"domain={host} verified+revoked" if domain_registered else "domain_api=501(sim)"
            return f"cert_id={cert_id}, wildcard_cert_id={wc_cert_id}, {dom_note}, key_redacted=ok"
        finally:
            if domain_registered:
                try:
                    rvisor.ingress.revoke_domain(host)
                except rvisor.RvisorError:
                    pass

    def case_acme_http01_challenge_lifecycle() -> str:
        host = f"net-acme-{suffix}.example.com"
        token = f"acme-tok-{suffix}"
        key_auth = f"{token}.thumbprint-{suffix}"
        domain_registered = False
        revoked = False
        try:
            try:
                rvisor.ingress.register_domain(host)
                domain_registered = True
            except rvisor.UnsupportedOperationError:
                domain_registered = False

            ch = rvisor.ingress.set_acme_http01(host, token, key_auth)
            if ch.hostname != host or ch.token != token or ch.key_authorization != key_auth:
                raise AssertionError(f"unexpected ACME challenge from PUT: {ch}")
            if ch.directory_version < 1:
                raise AssertionError(f"expected directory_version >= 1, got {ch.directory_version}")

            fetched = rvisor.ingress.lookup_acme_http01(host, token)
            if (
                fetched.hostname != host
                or fetched.token != token
                or fetched.key_authorization != key_auth
            ):
                raise AssertionError(f"ACME challenge lookup mismatch: {fetched} != {ch}")

            try:
                rvisor.ingress.lookup_acme_http01(host, f"missing-{suffix}")
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("expected 404 NotFoundError for missing ACME challenge token")

            if domain_registered:
                rev = rvisor.ingress.revoke_domain(host)
                revoked = True
                if rev.ownership_state != "revoked":
                    raise AssertionError(f"expected revoked domain, got {rev}")
                # Revoking the domain must fail-closed ACME lookup with 404.
                try:
                    rvisor.ingress.lookup_acme_http01(host, token)
                except rvisor.NotFoundError:
                    pass
                else:
                    raise AssertionError(
                        "expected 404 NotFoundError on ACME lookup after domain revocation"
                    )
                return f"host={host} token={token} (put/get/404-missing/revoke->404 ok)"
            return f"host={host} token={token} (put/get/404-missing ok, domain_api=501)"
        finally:
            if domain_registered and not revoked:
                try:
                    rvisor.ingress.revoke_domain(host)
                except rvisor.RvisorError:
                    pass

    def case_net_auth_and_tenant_isolation() -> str:
        if not resolve_api_key():
            return "auth disabled on target stack (unauthenticated mode)"

        api_url = resolve_api_url()
        # 1. Unauthenticated callers must fail closed with HTTP 401 on certs, tokens, and ACME.
        with rvisor.connect(api_url, api_key="") as unauth:
            for label, call in [
                ("GET /v1/ingress/certs", lambda: unauth.list_certs()),
                (
                    "GET /v1/service-tokens",
                    lambda: unauth.list_workspace_service_tokens(tenant_id=1),
                ),
                (
                    "GET /v1/ingress/acme/...",
                    lambda: unauth.lookup_acme_http01(f"unauth-{suffix}.example.com", "tok"),
                ),
            ]:
                try:
                    call()
                except rvisor.ApiError as exc:
                    if exc.status != 401:
                        raise AssertionError(f"expected HTTP 401 on {label}, got {exc.status}")
                else:
                    raise AssertionError(f"expected HTTP 401 without key on {label}")

        # 2. Cross-tenant isolation and admin-only boundaries (when /v1/tenants is supported).
        tid_a = 60_000 + secrets.randbelow(15_000)
        tid_b = tid_a + 1
        try:
            ta = rvisor.tenants.create(tid_a, name=f"e2e-net-a-{suffix}", issue_key=True)
            tb = rvisor.tenants.create(tid_b, name=f"e2e-net-b-{suffix}", issue_key=True)
        except rvisor.UnsupportedOperationError:
            return "fail_closed_401_ok (tenant API 501 on sim)"

        if not ta.api_key or not tb.api_key:
            raise AssertionError("expected issued tenant API keys for isolation check")

        cid_a = 900_000 + secrets.randbelow(50_000)
        cert_pem = f"-----BEGIN CERTIFICATE-----\nTENANTA{suffix}\n-----END CERTIFICATE-----\n"
        key_pem = f"-----BEGIN PRIVATE KEY-----\nTENANTA_KEY_{suffix}\n-----END PRIVATE KEY-----\n"

        with (
            rvisor.connect(api_url, api_key=ta.api_key) as client_a,
            rvisor.connect(api_url, api_key=tb.api_key) as client_b,
        ):
            client_a.store_cert(cid_a, cert_pem, key_pem)
            if cid_a in {c.cert_id for c in client_b.list_certs().certificates}:
                raise AssertionError("tenant B saw tenant A certificate in list_certs")
            try:
                client_b.get_cert(cid_a)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("tenant B fetched tenant A certificate")

            tok_a = client_a.issue_workspace_service_token(label="tenant-a")
            try:
                if tok_a.token_id in {t.token_id for t in client_b.list_workspace_service_tokens().tokens}:
                    raise AssertionError("tenant B saw tenant A workspace service token")
            finally:
                client_a.revoke_workspace_service_token(tok_a.token_id)

            # Tenant key cannot store a platform wildcard cert (admin-only -> 403).
            try:
                client_a.store_cert(cid_a + 1, cert_pem, key_pem, is_wildcard=True)
            except rvisor.ApiError as exc:
                if exc.status != 403:
                    raise AssertionError(
                        f"expected HTTP 403 on tenant wildcard cert store, got {exc.status}"
                    )
            else:
                raise AssertionError("expected HTTP 403 when tenant stores wildcard cert")

            # Tenant key cannot query ACME HTTP-01 lookup (admin/edge-only -> 403).
            try:
                client_a.lookup_acme_http01(f"iso-{suffix}.example.com", "tok")
            except rvisor.ApiError as exc:
                if exc.status != 403:
                    raise AssertionError(
                        f"expected HTTP 403 on tenant ACME lookup, got {exc.status}"
                    )
            else:
                raise AssertionError("expected HTTP 403 when tenant calls ACME lookup")

        return f"fail_closed_401_ok, tenant_isolation({tid_a}!={tid_b})_404+403_ok"

    for name, fn in [
        ("ingress_route_auth_mode_and_lookup", case_ingress_route_auth_mode_and_lookup),
        ("service_bearer_tokens_lifecycle", case_service_bearer_tokens_lifecycle),
        ("custom_domain_and_tls_certs_lifecycle", case_custom_domain_and_tls_certs_lifecycle),
        ("acme_http01_challenge_lifecycle", case_acme_http01_challenge_lifecycle),
        ("net_auth_and_tenant_isolation", case_net_auth_and_tenant_isolation),
    ]:
        results.append(_run_case("net", name, fn, strict=strict))
    return results


