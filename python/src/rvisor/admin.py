"""Operator, admin, registry, and `/v1/frontend/*` / `/v1/internal/*` surface (`rvisor.admin`)."""

from __future__ import annotations

from typing import Any

from .client import Client
from .errors import TransportError
from .registry import RegistryClient
from .types import (
    AcmeChallenge,
    AliasBinding,
    AliasListResponse,
    ApiKeyMetadata,
    CertificateList,
    CertificateMetadata,
    CronTriggerList,
    CustomDomainRecord,
    DeleteAliasResponse,
    DeleteIngressRouteResponse,
    FrontendQuotasResponse,
    FrontendSandboxItem,
    FrontendSandboxResponse,
    FrontendSandboxesResponse,
    FrontendSandboxesSummary,
    FrontendWorkersResponse,
    FrontendWorkersSummary,
    FunctionPoolList,
    FunctionQueueSample,
    IngressLookupResponse,
    IngressRouteRecord,
    IssuedApiKey,
    IssuedServiceToken,
    RevokedServiceToken,
    ScaleFunctionResponse,
    ServiceAuthMode,
    ServiceTokenList,
    ServiceTokenMetadata,
    ShardQuotaUsage,
    StoreCertificateRequest,
    TenantQuotaSnapshot,
    TenantRecord,
    TierQuotaConfig,
    TierQuotaUsage,
    WorkerInfo,
    validate_function_name,
    validate_ingress_segment,
    validate_job_id,
    validate_path_segment,
)
from .workflows import (
    WorkflowListResponse,
    WorkflowRunRecord,
    WorkflowRunRecordStatus,
    WorkflowStepCheckpointResponse,
    WorkflowStepStatus,
    _U32_MAX,
    _append_tenant_query,
    _validate_non_zero_tenant_id,
    validate_output_digest,
    validate_run_id,
    validate_step_error,
    validate_step_key,
    validate_workflow_name,
)


class AdminClient(Client):
    """Operator & admin HTTP client for fleet, tenant, ingress, frontend, and internal APIs."""

    # ------------------------------------------------------------------
    # Fleet Workers & Read-Only `/v1/frontend/*` Display Views
    # ------------------------------------------------------------------

    def list_workers(self) -> list[WorkerInfo]:
        """List registered workers (`GET /v1/workers`)."""
        resp = self._request("GET", "/v1/workers")
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict) and isinstance(parsed.get("workers"), list):
            items = parsed["workers"]
        elif isinstance(parsed, list):
            items = parsed
        else:
            raise TransportError("expected JSON worker list from GET /v1/workers")
        return [WorkerInfo.from_dict(item) for item in items]

    def frontend_sandboxes(self) -> FrontendSandboxesResponse:
        """Read-only JSON display summary of sandboxes (`GET /v1/frontend/sandboxes`)."""
        resp = self._request("GET", "/v1/frontend/sandboxes")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/frontend/sandboxes")
        return FrontendSandboxesResponse.from_dict(parsed)

    def frontend_sandbox(self, job_id: str) -> FrontendSandboxResponse:
        """Read-only JSON display view of one sandbox (`GET /v1/frontend/sandboxes/<id>`)."""
        jid = validate_job_id(job_id)
        resp = self._request("GET", f"/v1/frontend/sandboxes/{jid}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/frontend/sandboxes/<id>")
        return FrontendSandboxResponse.from_dict(parsed)

    def frontend_workers(self) -> FrontendWorkersResponse:
        """Read-only JSON display summary of workers (`GET /v1/frontend/workers`)."""
        resp = self._request("GET", "/v1/frontend/workers")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/frontend/workers")
        return FrontendWorkersResponse.from_dict(parsed)

    def frontend_quotas(self, *, tenant_id: int | None = None) -> FrontendQuotasResponse:
        """Read-only JSON display of tenant quotas (`GET /v1/frontend/quotas`)."""
        if tenant_id is not None:
            tid = self._validate_u64(tenant_id, "tenant_id")
            path = f"/v1/frontend/quotas?tenant_id={tid}"
        else:
            path = "/v1/frontend/quotas"
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/frontend/quotas")
        return FrontendQuotasResponse.from_dict(parsed)

    # ------------------------------------------------------------------
    # Aliases
    # ------------------------------------------------------------------

    def list_aliases(self) -> AliasListResponse:
        """List alias bindings (`GET /v1/aliases`)."""
        resp = self._request("GET", "/v1/aliases")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/aliases")
        return AliasListResponse.from_dict(parsed)

    def get_alias(self, alias: str) -> AliasBinding:
        """Inspect one alias binding (`GET /v1/aliases/<alias>`)."""
        seg = validate_path_segment(alias, "alias")
        resp = self._request("GET", f"/v1/aliases/{seg}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/aliases/<alias>")
        return AliasBinding.from_dict(parsed)

    def set_alias(
        self,
        alias: str,
        job_id: str,
        *,
        network_id: int | None = None,
    ) -> AliasBinding:
        """Bind or re-point an alias (`PUT /v1/aliases/<alias>`)."""
        seg = validate_path_segment(alias, "alias")
        payload: dict[str, Any] = {"job_id": validate_job_id(job_id)}
        if network_id is not None:
            payload["network_id"] = self._validate_u64(network_id, "network_id")
        resp = self._request("PUT", f"/v1/aliases/{seg}", json_body=payload, idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PUT /v1/aliases/<alias>")
        return AliasBinding.from_dict(parsed)

    def delete_alias(self, alias: str) -> DeleteAliasResponse:
        """Delete an alias binding (`DELETE /v1/aliases/<alias>`)."""
        seg = validate_path_segment(alias, "alias")
        resp = self._request("DELETE", f"/v1/aliases/{seg}", idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/aliases/<alias>")
        return DeleteAliasResponse.from_dict(parsed)

    # ------------------------------------------------------------------
    # Tenants, API Keys & Quotas
    # ------------------------------------------------------------------

    def create_tenant(
        self,
        tenant_id: int,
        *,
        name: str | None = None,
        quota_mode: str | None = None,
        enabled: bool | None = None,
        issue_key: bool = False,
        api_key: str | None = None,
    ) -> TenantRecord:
        """Create a tenant (`POST /v1/tenants`, admin-only)."""
        payload: dict[str, Any] = {
            "tenant_id": self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        }
        if name is not None:
            payload["name"] = str(name)
        if quota_mode is not None:
            payload["quota_mode"] = str(quota_mode)
        if enabled is not None:
            payload["enabled"] = bool(enabled)
        if issue_key:
            payload["issue_key"] = True
        if api_key is not None:
            payload["api_key"] = str(api_key)
        resp = self._request("POST", "/v1/tenants", json_body=payload)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/tenants")
        return TenantRecord.from_dict(parsed)

    def list_tenants(self) -> list[TenantRecord]:
        """List visible tenants (`GET /v1/tenants`)."""
        resp = self._request("GET", "/v1/tenants")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict) or not isinstance(parsed.get("tenants"), list):
            raise TransportError("expected JSON object with 'tenants' array from GET /v1/tenants")
        return [TenantRecord.from_dict(t) for t in parsed["tenants"]]

    def get_tenant(self, tenant_id: int) -> TenantRecord:
        """Fetch one tenant record and its key metadata (`GET /v1/tenants/<id>`)."""
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        resp = self._request("GET", f"/v1/tenants/{tid}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/tenants/<id>")
        return TenantRecord.from_dict(parsed)

    def issue_tenant_key(
        self,
        tenant_id: int,
        *,
        label: str | None = None,
        api_key: str | None = None,
    ) -> IssuedApiKey:
        """Issue or register a tenant API key (`POST /v1/tenants/<id>/keys`, admin-only)."""
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        payload: dict[str, Any] = {}
        if label is not None:
            payload["label"] = str(label)
        if api_key is not None:
            payload["api_key"] = str(api_key)
        resp = self._request("POST", f"/v1/tenants/{tid}/keys", json_body=payload)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/tenants/<id>/keys")
        return IssuedApiKey.from_dict(parsed)

    def list_tenant_keys(self, tenant_id: int) -> list[ApiKeyMetadata]:
        """List API key metadata for a tenant (`GET /v1/tenants/<id>/keys`)."""
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        resp = self._request("GET", f"/v1/tenants/{tid}/keys")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict) or not isinstance(parsed.get("keys"), list):
            raise TransportError("expected JSON object with 'keys' array")
        return [ApiKeyMetadata.from_dict(k) for k in parsed["keys"]]

    def get_tenant_quotas(self, tenant_id: int) -> TenantQuotaSnapshot:
        """Fetch live quota snapshot for one tenant (`GET /v1/tenants/<id>/quotas`)."""
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        resp = self._request("GET", f"/v1/tenants/{tid}/quotas")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/tenants/<id>/quotas")
        return TenantQuotaSnapshot.from_dict(parsed)

    # ------------------------------------------------------------------
    # Ingress Routes, Custom Domains, ACME & TLS Certificates
    # ------------------------------------------------------------------

    def upsert_ingress_route(
        self,
        hostname: str,
        *,
        job_id: str,
        port: int = 8080,
        network_id: int | None = None,
        exposure_mode: str = "shared_proxy",
        tls_mode: str = "terminate",
        auth_mode: str | ServiceAuthMode | None = None,
        cert_id: int | None = None,
        tenant_id: int | None = None,
    ) -> IngressRouteRecord:
        """Upsert a shared-address ingress route (`POST /v1/ingress/routes`)."""
        host = validate_path_segment(hostname, "hostname")
        if not isinstance(port, int) or isinstance(port, bool) or port < 0 or port > 65535:
            raise ValueError(f"port must be in 0..65535, got {port!r}")
        target: dict[str, Any] = {
            "kind": "single_job",
            "job_id": validate_job_id(job_id),
            "port": port,
            "tls_mode": str(tls_mode),
        }
        if network_id is not None:
            target["network_id"] = self._validate_u64(network_id, "network_id")
        if auth_mode is not None:
            target["auth_mode"] = ServiceAuthMode.coerce(auth_mode).value
        payload: dict[str, Any] = {
            "hostname": host,
            "exposure_mode": str(exposure_mode),
            "target": target,
        }
        if cert_id is not None:
            payload["cert_id"] = self._validate_u64(cert_id, "cert_id")
        if tenant_id is not None:
            payload["tenant_id"] = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        resp = self._request("POST", "/v1/ingress/routes", json_body=payload)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/ingress/routes")
        return IngressRouteRecord.from_dict(parsed)

    def delete_ingress_route(self, hostname: str) -> DeleteIngressRouteResponse:
        """Delete an ingress route (`DELETE /v1/ingress/routes?host=<hostname>`)."""
        host = validate_path_segment(hostname, "hostname")
        resp = self._request("DELETE", f"/v1/ingress/routes?host={host}", idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/ingress/routes")
        return DeleteIngressRouteResponse.from_dict(parsed)

    def lookup_ingress(self, hostname: str) -> IngressLookupResponse:
        """Resolve a hostname in the ingress directory (`GET /v1/ingress/lookup?host=...`)."""
        host = validate_path_segment(hostname, "hostname")
        resp = self._request("GET", f"/v1/ingress/lookup?host={host}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/ingress/lookup")
        return IngressLookupResponse.from_dict(parsed)

    def register_ingress_domain(self, hostname: str) -> CustomDomainRecord:
        """Register a custom domain (`POST /v1/ingress/domains`)."""
        host = validate_path_segment(hostname, "hostname")
        resp = self._request("POST", "/v1/ingress/domains", json_body={"hostname": host})
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/ingress/domains")
        return CustomDomainRecord.from_dict(parsed)

    def get_ingress_domain(self, hostname: str) -> CustomDomainRecord:
        """Fetch custom domain ownership state (`GET /v1/ingress/domains/<hostname>`)."""
        host = validate_path_segment(hostname, "hostname")
        resp = self._request("GET", f"/v1/ingress/domains/{host}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/ingress/domains/<host>")
        return CustomDomainRecord.from_dict(parsed)

    def verify_ingress_domain(self, hostname: str, txt_token: str) -> CustomDomainRecord:
        """Verify custom domain DNS TXT token (`POST /v1/ingress/domains/<host>/verify`, admin)."""
        host = validate_path_segment(hostname, "hostname")
        resp = self._request(
            "POST",
            f"/v1/ingress/domains/{host}/verify",
            json_body={"txt_token": str(txt_token)},
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/ingress/domains/<host>/verify")
        return CustomDomainRecord.from_dict(parsed)

    def revoke_ingress_domain(self, hostname: str) -> CustomDomainRecord:
        """Revoke a custom domain (`POST /v1/ingress/domains/<hostname>/revoke`)."""
        host = validate_path_segment(hostname, "hostname")
        resp = self._request("POST", f"/v1/ingress/domains/{host}/revoke", idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/ingress/domains/<host>/revoke")
        return CustomDomainRecord.from_dict(parsed)

    def set_acme_http01(
        self,
        hostname: str,
        token: str,
        key_authorization: str,
    ) -> AcmeChallenge:
        """Publish an ACME HTTP-01 challenge (`PUT /v1/ingress/acme/<host>/<token>`)."""
        host = validate_ingress_segment(hostname, "hostname")
        tok = validate_ingress_segment(token, "token")
        if not isinstance(key_authorization, str) or not key_authorization.strip():
            raise ValueError("key_authorization must be a non-empty string")
        resp = self._request(
            "PUT",
            f"/v1/ingress/acme/{host}/{tok}",
            json_body={"key_authorization": key_authorization},
            idempotent=True,
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PUT /v1/ingress/acme/<host>/<token>")
        return AcmeChallenge.from_dict(parsed)

    def lookup_acme_http01(self, hostname: str, token: str) -> AcmeChallenge:
        """Look up an ACME HTTP-01 challenge (`GET /v1/ingress/acme/<host>/<token>`, admin/edge)."""
        host = validate_ingress_segment(hostname, "hostname")
        tok = validate_ingress_segment(token, "token")
        resp = self._request("GET", f"/v1/ingress/acme/{host}/{tok}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/ingress/acme/<host>/<token>")
        return AcmeChallenge.from_dict(parsed)

    def store_cert(
        self,
        cert_id: int | StoreCertificateRequest,
        cert_chain_pem: str | None = None,
        private_key: str | None = None,
        *,
        hostname: str | None = None,
        is_wildcard: bool = False,
        tenant_id: int | None = None,
        expires_at_unix_ms: int | None = None,
    ) -> CertificateMetadata:
        """Store an ingress TLS certificate (`POST /v1/ingress/certs`)."""
        if isinstance(cert_id, StoreCertificateRequest):
            req = cert_id
            cid_val = req.cert_id
            pem_val = req.cert_chain_pem
            key_val = req.private_key
            host_val = req.hostname
            wildcard_val = req.is_wildcard
            tid_val = req.tenant_id
            exp_val = req.expires_at_unix_ms
        else:
            cid_val = cert_id
            pem_val = cert_chain_pem
            key_val = private_key
            host_val = hostname
            wildcard_val = is_wildcard
            tid_val = tenant_id
            exp_val = expires_at_unix_ms

        cid = self._validate_u64(cid_val, "cert_id", non_zero=True)
        if not isinstance(pem_val, str) or not pem_val.strip():
            raise ValueError("cert_chain_pem must be a non-empty string")
        if not isinstance(key_val, str) or not key_val.strip():
            raise ValueError("private_key must be a non-empty string")

        payload: dict[str, Any] = {
            "cert_id": cid,
            "cert_chain_pem": pem_val,
            "private_key": key_val,
        }
        if host_val is not None:
            payload["hostname"] = validate_ingress_segment(host_val, "hostname")
        if wildcard_val:
            payload["is_wildcard"] = True
        if tid_val is not None:
            payload["tenant_id"] = self._validate_u64(tid_val, "tenant_id", non_zero=True)
        if exp_val is not None:
            payload["expires_at_unix_ms"] = self._validate_u64(exp_val, "expires_at_unix_ms")

        resp = self._request("POST", "/v1/ingress/certs", json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/ingress/certs")
        return CertificateMetadata.from_dict(parsed)

    def list_certs(self, *, tenant_id: int | None = None) -> CertificateList:
        """List stored ingress TLS certificate metadata (`GET /v1/ingress/certs`)."""
        if tenant_id is not None:
            tid = self._validate_u64(tenant_id, "tenant_id")
            path = f"/v1/ingress/certs?tenant_id={tid}"
        else:
            path = "/v1/ingress/certs"
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/ingress/certs")
        return CertificateList.from_dict(parsed)

    def get_cert(
        self,
        cert_id: int,
        *,
        tenant_id: int | None = None,
    ) -> CertificateMetadata:
        """Fetch metadata for one stored ingress TLS certificate (`GET /v1/ingress/certs/<id>`)."""
        cid = self._validate_u64(cert_id, "cert_id", non_zero=True)
        if tenant_id is not None:
            tid = self._validate_u64(tenant_id, "tenant_id")
            path = f"/v1/ingress/certs/{cid}?tenant_id={tid}"
        else:
            path = f"/v1/ingress/certs/{cid}"
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/ingress/certs/<id>")
        return CertificateMetadata.from_dict(parsed)

    store_ingress_cert = store_cert
    list_ingress_certs = list_certs
    get_ingress_cert = get_cert

    # ------------------------------------------------------------------
    # Service & Workspace Bearer Tokens
    # ------------------------------------------------------------------

    def issue_service_token(
        self,
        service_id: str,
        *,
        label: str | None = None,
        tenant_id: int | None = None,
    ) -> IssuedServiceToken:
        """Mint a service-scoped bearer token (`POST /v1/services/<service_id>/tokens`)."""
        sid = validate_path_segment(service_id, "service_id")
        path = self._with_optional_tenant_query(f"/v1/services/{sid}/tokens", tenant_id)
        payload: dict[str, Any] = {}
        if label is not None:
            payload["label"] = str(label)
        resp = self._request("POST", path, json_body=payload)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/services/<service_id>/tokens")
        return IssuedServiceToken.from_dict(parsed)

    def list_service_tokens(
        self,
        service_id: str,
        *,
        tenant_id: int | None = None,
    ) -> ServiceTokenList:
        """List service-scoped bearer tokens (`GET /v1/services/<service_id>/tokens`)."""
        sid = validate_path_segment(service_id, "service_id")
        path = self._with_optional_tenant_query(f"/v1/services/{sid}/tokens", tenant_id)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/services/<service_id>/tokens")
        return ServiceTokenList.from_dict(parsed)

    def revoke_service_token(
        self,
        service_id: str,
        token_id: str,
        *,
        tenant_id: int | None = None,
    ) -> RevokedServiceToken:
        """Revoke one service-scoped bearer token (`DELETE /v1/services/<service_id>/tokens/<token_id>`)."""
        sid = validate_path_segment(service_id, "service_id")
        tid = validate_path_segment(token_id, "token_id")
        path = self._with_optional_tenant_query(f"/v1/services/{sid}/tokens/{tid}", tenant_id)
        resp = self._request("DELETE", path, idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from DELETE /v1/services/<service_id>/tokens/<token_id>"
            )
        return RevokedServiceToken.from_dict(parsed)

    def issue_workspace_service_token(
        self,
        *,
        label: str | None = None,
        tenant_id: int | None = None,
    ) -> IssuedServiceToken:
        """Mint a workspace-scoped bearer token (`POST /v1/service-tokens`)."""
        path = self._with_optional_tenant_query("/v1/service-tokens", tenant_id)
        payload: dict[str, Any] = {}
        if label is not None:
            payload["label"] = str(label)
        resp = self._request("POST", path, json_body=payload)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/service-tokens")
        return IssuedServiceToken.from_dict(parsed)

    def list_workspace_service_tokens(
        self,
        *,
        tenant_id: int | None = None,
    ) -> ServiceTokenList:
        """List workspace-scoped bearer tokens (`GET /v1/service-tokens`)."""
        path = self._with_optional_tenant_query("/v1/service-tokens", tenant_id)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/service-tokens")
        return ServiceTokenList.from_dict(parsed)

    def revoke_workspace_service_token(
        self,
        token_id: str,
        *,
        tenant_id: int | None = None,
    ) -> RevokedServiceToken:
        """Revoke one workspace-scoped bearer token (`DELETE /v1/service-tokens/<token_id>`)."""
        tid = validate_path_segment(token_id, "token_id")
        path = self._with_optional_tenant_query(f"/v1/service-tokens/{tid}", tenant_id)
        resp = self._request("DELETE", path, idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/service-tokens/<token_id>")
        return RevokedServiceToken.from_dict(parsed)

    # ------------------------------------------------------------------
    # Internal Control-Plane Routes (`/v1/internal/*` & Workflow Runner)
    # ------------------------------------------------------------------

    def list_internal_functions(self) -> FunctionPoolList:
        """List all function pools across tenants (`GET /v1/internal/functions`, admin-only)."""
        resp = self._request("GET", "/v1/internal/functions")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/internal/functions")
        out = FunctionPoolList.from_dict(parsed)
        for pool in out.functions:
            self._require_internal_function_pool(pool)
        return out

    def scale_internal_function(
        self,
        tenant_id: int,
        name: str,
        revision: int,
        desired_replicas: int,
        sample: FunctionQueueSample,
    ) -> ScaleFunctionResponse:
        """Admin-only replica scaling (`POST /v1/internal/functions/scale`)."""
        tid = self._validate_u64(tenant_id, "tenant_id")
        validated_name = validate_function_name(name)
        rev = self._validate_u64(revision, "revision", non_zero=True)
        desired = self._validate_u32(desired_replicas, "desired_replicas")
        if not isinstance(sample, FunctionQueueSample):
            raise ValueError("sample must be a FunctionQueueSample")
        sample_payload = {
            "queued": self._validate_u64(sample.queued, "sample.queued"),
            "in_flight": self._validate_u64(sample.in_flight, "sample.in_flight"),
            "oldest_queued_age_ms": self._validate_u64(
                sample.oldest_queued_age_ms, "sample.oldest_queued_age_ms"
            ),
            "sampled_at_unix_ms": self._validate_u64(
                sample.sampled_at_unix_ms, "sample.sampled_at_unix_ms"
            ),
        }
        payload = {
            "tenant_id": tid,
            "name": validated_name,
            "revision": rev,
            "desired_replicas": desired,
            "sample": sample_payload,
        }
        resp = self._request("POST", "/v1/internal/functions/scale", json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/internal/functions/scale")
        return ScaleFunctionResponse.from_dict(parsed)

    def list_internal_cron_triggers(self, *, tenant_id: int | None = None) -> CronTriggerList:
        """Admin-only discovery listing cron triggers (`GET /v1/internal/triggers/cron[?tenant_id=...]`)."""
        path = self._with_optional_tenant_query("/v1/internal/triggers/cron", tenant_id)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/internal/triggers/cron")
        return CronTriggerList.from_dict(parsed)

    def list_internal_workflows(self, *, tenant_id: int | None = None) -> WorkflowListResponse:
        """List workflows across tenants (`GET /v1/internal/workflows`, admin-only)."""
        tid = _validate_non_zero_tenant_id(tenant_id)
        path = _append_tenant_query("/v1/internal/workflows", tid)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/internal/workflows")
        return WorkflowListResponse.from_dict(parsed)

    def claim_workflow_runner(
        self,
        name: str,
        run_id: str,
        *,
        job_id: str,
        attempt: int,
        tenant_id: int | None = None,
    ) -> WorkflowRunRecord:
        """Claim runner ownership for a workflow run (`POST /v1/workflows/<name>/runs/<run_id>/runner`)."""
        validated_name = validate_workflow_name(name)
        validated_run_id = validate_run_id(run_id)
        validated_job_id = validate_job_id(job_id)
        if (
            isinstance(attempt, bool)
            or not isinstance(attempt, int)
            or attempt < 1
            or attempt > _U32_MAX
        ):
            raise ValueError("`attempt` must be an integer >= 1")
        tid = _validate_non_zero_tenant_id(tenant_id)

        payload: dict[str, Any] = {
            "job_id": validated_job_id,
            "attempt": attempt,
        }
        if tid is not None:
            payload["tenant_id"] = tid

        path = _append_tenant_query(
            f"/v1/workflows/{validated_name}/runs/{validated_run_id}/runner",
            tid,
        )
        resp = self._request("POST", path, json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from POST /v1/workflows/<name>/runs/<id>/runner"
            )
        return WorkflowRunRecord.from_dict(parsed)

    def record_workflow_step(
        self,
        name: str,
        run_id: str,
        step_key: str,
        *,
        status: WorkflowStepStatus | str,
        tenant_id: int | None = None,
        output_digest: str | None = None,
        error: str | None = None,
        attempt: int | None = None,
        complete_run: WorkflowRunRecordStatus | str | None = None,
        job_id: str | None = None,
    ) -> WorkflowStepCheckpointResponse:
        """Record or advance a durable step checkpoint (`POST /v1/workflows/<name>/runs/<run_id>/steps/<step_key>`)."""
        validated_name = validate_workflow_name(name)
        validated_run_id = validate_run_id(run_id)
        validated_step_key = validate_step_key(step_key)
        tid = _validate_non_zero_tenant_id(tenant_id)
        step_status = WorkflowStepStatus.coerce(status)

        payload: dict[str, Any] = {"status": step_status.value}
        if tid is not None:
            payload["tenant_id"] = tid
        if output_digest is not None:
            payload["output_digest"] = validate_output_digest(output_digest)
        if error is not None:
            payload["error"] = validate_step_error(error)
        if attempt is not None:
            if isinstance(attempt, bool) or not isinstance(attempt, int) or attempt < 1 or attempt > _U32_MAX:
                raise ValueError("`attempt` must be an integer >= 1")
            payload["attempt"] = attempt
        if complete_run is not None:
            target = WorkflowRunRecordStatus.coerce(complete_run)
            if target not in (WorkflowRunRecordStatus.SUCCEEDED, WorkflowRunRecordStatus.FAILED):
                raise ValueError("`complete_run` must be `succeeded` or `failed`")
            payload["complete_run"] = target.value
        if job_id is not None:
            payload["job_id"] = validate_job_id(job_id)

        path = _append_tenant_query(
            f"/v1/workflows/{validated_name}/runs/{validated_run_id}/steps/{validated_step_key}",
            tid,
        )
        resp = self._request("POST", path, json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from POST /v1/workflows/<name>/runs/<id>/steps/<key>"
            )
        return WorkflowStepCheckpointResponse.from_dict(parsed)


__all__ = [
    "AdminClient",
    "RegistryClient",
    "WorkerInfo",
    "FrontendSandboxesSummary",
    "FrontendSandboxItem",
    "FrontendSandboxesResponse",
    "FrontendSandboxResponse",
    "FrontendWorkersSummary",
    "FrontendWorkersResponse",
    "TierQuotaConfig",
    "ShardQuotaUsage",
    "TierQuotaUsage",
    "TenantQuotaSnapshot",
    "FrontendQuotasResponse",
    "AliasBinding",
    "AliasListResponse",
    "DeleteAliasResponse",
    "ApiKeyMetadata",
    "IssuedApiKey",
    "TenantRecord",
    "IngressRouteRecord",
    "DeleteIngressRouteResponse",
    "IngressLookupResponse",
    "CustomDomainRecord",
    "ServiceAuthMode",
    "ServiceTokenMetadata",
    "IssuedServiceToken",
    "ServiceTokenList",
    "RevokedServiceToken",
    "AcmeChallenge",
    "StoreCertificateRequest",
    "CertificateMetadata",
    "CertificateList",
    "ScaleFunctionResponse",
    "WorkflowStepCheckpointResponse",
]
