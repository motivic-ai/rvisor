"""Operator, admin, registry, and `/internal/v1/*` surface (`rvisor.admin`)."""

from __future__ import annotations

import json
import os
import urllib.parse
from typing import Any

from .client import Client
from .errors import ConfigurationError, TransportError
from .registry import RegistryClient
from .transport import HttpTransport, RawHttpResponse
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
    FunctionPoolList,
    FunctionQueueSample,
    FunctionStatus,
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
    VERSION_ENDPOINT_PATH,
    VersionInfo,
    WorkerInfo,
    X_RVISOR_BINARY_VERSION_HEADER,
    validate_cert_id,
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
    """Operator & admin HTTP client for fleet, tenant, ingress, and `/internal/v1/*` APIs."""

    def __init__(
        self,
        url: str | None = None,
        *,
        internal_url: str | None = None,
        api_key: str | None = None,
        timeout: float = 30.0,
        pool_size: int = 16,
        keep_alive: bool = True,
        rpc_url: str | None = None,
        rpc_ca_cert: str | None = None,
        rpc_server_name: str | None = None,
    ) -> None:
        super().__init__(
            url,
            api_key=api_key,
            timeout=timeout,
            pool_size=pool_size,
            keep_alive=keep_alive,
            rpc_url=rpc_url,
            rpc_ca_cert=rpc_ca_cert,
            rpc_server_name=rpc_server_name,
        )
        resolved_internal = (
            internal_url.strip()
            if isinstance(internal_url, str) and internal_url.strip()
            else (
                os.environ.get("RVISOR_INTERNAL_URL", "").strip()
                or (url.strip() if isinstance(url, str) and url.strip() else None)
            )
        )
        if resolved_internal and (self._transport is None or resolved_internal.rstrip("/") != self._transport.base_url.rstrip("/")):
            self._internal_transport: HttpTransport | None = HttpTransport(
                resolved_internal, timeout=timeout, pool_size=pool_size, keep_alive=keep_alive
            )
            self._owns_internal_transport = True
        else:
            self._internal_transport = self._transport
            self._owns_internal_transport = False

    @property
    def internal_url(self) -> str:
        if self._internal_transport is not None:
            return self._internal_transport.base_url
        return self.base_url

    def close(self) -> None:
        if getattr(self, "_owns_internal_transport", False) and self._internal_transport is not None:
            self._internal_transport.close()
        super().close()

    def _internal_request(
        self,
        method: str,
        path: str,
        *,
        json_body: Any | None = None,
        extra_headers: dict[str, str] | None = None,
        timeout: float | None = None,
        idempotent: bool | None = None,
    ) -> RawHttpResponse:
        transport = getattr(self, "_internal_transport", None) or self._transport
        if transport is None:
            raise ConfigurationError(
                f"{method} {path} needs an internal HTTP URL (`internal_url` or RVISOR_INTERNAL_URL)"
            )
        if transport is self._transport:
            return self._request(
                method,
                path,
                json_body=json_body,
                extra_headers=extra_headers,
                timeout=timeout,
                idempotent=idempotent,
            )
        body_bytes: bytes | None = None
        has_json = json_body is not None
        if has_json:
            body_bytes = json.dumps(json_body, separators=(",", ":")).encode("utf-8")
        headers = self._base_headers(extra=extra_headers, has_json_body=has_json)
        is_idem = (method.upper() in ("GET", "HEAD", "DELETE", "PUT")) if idempotent is None else idempotent
        resp = transport.request(
            method,
            path,
            headers=headers,
            body=body_bytes,
            timeout=timeout,
            idempotent=is_idem,
        )
        if resp.status >= 400:
            self._raise_api_error(resp, path=path)
        return resp

    # ------------------------------------------------------------------
    # Internal Version & Fleet Workers (`/internal/v1/*`)
    # ------------------------------------------------------------------

    def version(self) -> VersionInfo:
        """Call `GET /internal/v1/version` and return server binary version metadata."""
        resp = self._internal_request("GET", VERSION_ENDPOINT_PATH)
        raw_hdr = resp.header(X_RVISOR_BINARY_VERSION_HEADER)
        header_tag = raw_hdr.strip() if raw_hdr and raw_hdr.strip() else None
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict):
            try:
                return VersionInfo.from_dict(parsed, header_tag=header_tag)
            except ValueError as exc:
                raise TransportError(f"invalid {VERSION_ENDPOINT_PATH} JSON payload: {exc}") from exc
        text = self._decode_text(resp).strip()
        try:
            return VersionInfo.from_text(text, header_tag=header_tag)
        except ValueError as exc:
            raise TransportError(str(exc)) from exc

    def list_workers(self) -> list[WorkerInfo]:
        """List registered workers (`GET /internal/v1/workers`)."""
        resp = self._internal_request("GET", "/internal/v1/workers")
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict) and isinstance(parsed.get("workers"), list):
            items = parsed["workers"]
        elif isinstance(parsed, list):
            items = parsed
        else:
            raise TransportError("expected JSON worker list from GET /internal/v1/workers")
        return [WorkerInfo.from_dict(item) for item in items]

    # ------------------------------------------------------------------
    # Aliases (`/v1/aliases` & `/internal/v1/aliases*`)
    # ------------------------------------------------------------------

    def list_aliases(self) -> AliasListResponse:
        """List alias bindings for the caller's tenant (`GET /v1/aliases`)."""
        resp = self._request("GET", "/v1/aliases")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/aliases")
        return AliasListResponse.from_dict(parsed)

    def lookup_alias(self, network_id: int, alias: str) -> AliasBinding:
        """Resolve one alias on a tenant network (`GET /internal/v1/aliases?network_id=...&alias=...`)."""
        nid = self._validate_u64(network_id, "network_id")
        seg = validate_path_segment(alias, "alias")
        q = urllib.parse.urlencode({"network_id": str(nid), "alias": seg})
        resp = self._internal_request("GET", f"/internal/v1/aliases?{q}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/aliases")
        return AliasBinding.from_dict(parsed)

    def get_alias(self, alias: str) -> AliasBinding:
        """Inspect one alias binding (`GET /internal/v1/aliases/<alias>`)."""
        seg = validate_path_segment(alias, "alias")
        resp = self._internal_request("GET", f"/internal/v1/aliases/{seg}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/aliases/<alias>")
        return AliasBinding.from_dict(parsed)

    def set_alias(
        self,
        alias: str,
        job_id: str,
        *,
        network_id: int | None = None,
    ) -> AliasBinding:
        """Bind or re-point an alias (`PUT /internal/v1/aliases/<alias>`)."""
        seg = validate_path_segment(alias, "alias")
        payload: dict[str, Any] = {"job_id": validate_job_id(job_id)}
        if network_id is not None:
            payload["network_id"] = self._validate_u64(network_id, "network_id")
        resp = self._internal_request("PUT", f"/internal/v1/aliases/{seg}", json_body=payload, idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PUT /internal/v1/aliases/<alias>")
        return AliasBinding.from_dict(parsed)

    def delete_alias(self, alias: str) -> DeleteAliasResponse:
        """Delete an alias binding (`DELETE /internal/v1/aliases/<alias>`)."""
        seg = validate_path_segment(alias, "alias")
        resp = self._internal_request("DELETE", f"/internal/v1/aliases/{seg}", idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /internal/v1/aliases/<alias>")
        return DeleteAliasResponse.from_dict(parsed)

    # ------------------------------------------------------------------
    # Tenants, API Keys & Quotas (`/internal/v1/tenants*`)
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
        """Create a tenant (`POST /internal/v1/tenants`, admin-only)."""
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
        resp = self._internal_request("POST", "/internal/v1/tenants", json_body=payload)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /internal/v1/tenants")
        return TenantRecord.from_dict(parsed)

    def list_tenants(self) -> list[TenantRecord]:
        """List visible tenants (`GET /internal/v1/tenants`)."""
        resp = self._internal_request("GET", "/internal/v1/tenants")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict) or not isinstance(parsed.get("tenants"), list):
            raise TransportError("expected JSON object with 'tenants' array from GET /internal/v1/tenants")
        return [TenantRecord.from_dict(t) for t in parsed["tenants"]]

    def get_tenant(self, tenant_id: int) -> TenantRecord:
        """Fetch one tenant record and its key metadata (`GET /internal/v1/tenants/<id>`)."""
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        resp = self._internal_request("GET", f"/internal/v1/tenants/{tid}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/tenants/<id>")
        return TenantRecord.from_dict(parsed)

    def issue_tenant_key(
        self,
        tenant_id: int,
        *,
        label: str | None = None,
        api_key: str | None = None,
    ) -> IssuedApiKey:
        """Issue or register a tenant API key (`POST /internal/v1/tenants/<id>/keys`, admin-only)."""
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        payload: dict[str, Any] = {}
        if label is not None:
            payload["label"] = str(label)
        if api_key is not None:
            payload["api_key"] = str(api_key)
        resp = self._internal_request("POST", f"/internal/v1/tenants/{tid}/keys", json_body=payload)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /internal/v1/tenants/<id>/keys")
        return IssuedApiKey.from_dict(parsed)

    def list_tenant_keys(self, tenant_id: int) -> list[ApiKeyMetadata]:
        """List API key metadata for a tenant (`GET /internal/v1/tenants/<id>/keys`)."""
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        resp = self._internal_request("GET", f"/internal/v1/tenants/{tid}/keys")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict) or not isinstance(parsed.get("keys"), list):
            raise TransportError("expected JSON object with 'keys' array")
        return [ApiKeyMetadata.from_dict(k) for k in parsed["keys"]]

    def get_tenant_quotas(self, tenant_id: int) -> TenantQuotaSnapshot:
        """Fetch live quota snapshot for one tenant (`GET /internal/v1/tenants/<id>/quotas`)."""
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
        resp = self._internal_request("GET", f"/internal/v1/tenants/{tid}/quotas")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/tenants/<id>/quotas")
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
        exposure_mode: str = "shared_proxy",
        tls_mode: str = "terminate",
        auth: str | ServiceAuthMode | None = None,
        cert_id: str | None = None,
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
        if auth is not None:
            target["auth"] = ServiceAuthMode.coerce(auth).value
        payload: dict[str, Any] = {
            "hostname": host,
            "exposure_mode": str(exposure_mode),
            "target": target,
        }
        if cert_id is not None:
            payload["cert_id"] = validate_cert_id(cert_id)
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
        """Resolve a hostname in the ingress directory (`GET /internal/v1/ingress/lookup?host=...`)."""
        host = validate_path_segment(hostname, "hostname")
        resp = self._internal_request("GET", f"/internal/v1/ingress/lookup?host={host}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/ingress/lookup")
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
        """Verify custom domain DNS TXT token (`POST /internal/v1/ingress/domains/<host>/verify`, admin)."""
        host = validate_path_segment(hostname, "hostname")
        resp = self._internal_request(
            "POST",
            f"/internal/v1/ingress/domains/{host}/verify",
            json_body={"txt_token": str(txt_token)},
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /internal/v1/ingress/domains/<host>/verify")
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
        """Publish an ACME HTTP-01 challenge (`PUT /internal/v1/ingress/acme/<host>/<token>`)."""
        host = validate_ingress_segment(hostname, "hostname")
        tok = validate_ingress_segment(token, "token")
        if not isinstance(key_authorization, str) or not key_authorization.strip():
            raise ValueError("key_authorization must be a non-empty string")
        resp = self._internal_request(
            "PUT",
            f"/internal/v1/ingress/acme/{host}/{tok}",
            json_body={"key_authorization": key_authorization},
            idempotent=True,
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PUT /internal/v1/ingress/acme/<host>/<token>")
        return AcmeChallenge.from_dict(parsed)

    def lookup_acme_http01(self, hostname: str, token: str) -> AcmeChallenge:
        """Look up an ACME HTTP-01 challenge (`GET /internal/v1/ingress/acme/<host>/<token>`, admin/edge)."""
        host = validate_ingress_segment(hostname, "hostname")
        tok = validate_ingress_segment(token, "token")
        resp = self._internal_request("GET", f"/internal/v1/ingress/acme/{host}/{tok}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/ingress/acme/<host>/<token>")
        return AcmeChallenge.from_dict(parsed)

    def store_cert(
        self,
        cert_chain_pem: str | StoreCertificateRequest,
        private_key: str | None = None,
        *,
        hostname: str | None = None,
        is_wildcard: bool = False,
        tenant_id: int | None = None,
        expires_at_unix_ms: int | None = None,
    ) -> CertificateMetadata:
        """Store an ingress TLS certificate (`POST /v1/ingress/certs`; server assigns `cert-*` ID)."""
        if isinstance(cert_chain_pem, StoreCertificateRequest):
            req = cert_chain_pem
            pem_val = req.cert_chain_pem
            key_val = req.private_key
            host_val = req.hostname
            wildcard_val = req.is_wildcard
            tid_val = req.tenant_id
            exp_val = req.expires_at_unix_ms
        else:
            pem_val = cert_chain_pem
            key_val = private_key
            host_val = hostname
            wildcard_val = is_wildcard
            tid_val = tenant_id
            exp_val = expires_at_unix_ms

        if not isinstance(pem_val, str) or not pem_val.strip():
            raise ValueError("cert_chain_pem must be a non-empty string")
        if not isinstance(key_val, str) or not key_val.strip():
            raise ValueError("private_key must be a non-empty string")

        payload: dict[str, Any] = {
            "cert_chain_pem": pem_val,
            "private_key": key_val,
        }
        if exp_val is not None:
            payload["expires_at_unix_ms"] = self._validate_u64(exp_val, "expires_at_unix_ms")

        if wildcard_val:
            resp = self._internal_request(
                "POST",
                "/internal/v1/ingress/wildcard-certs",
                json_body=payload,
                idempotent=False,
            )
            parsed = self._try_parse_json(resp)
            if not isinstance(parsed, dict):
                raise TransportError(
                    "expected JSON object from POST /internal/v1/ingress/wildcard-certs"
                )
            return CertificateMetadata.from_dict(parsed)

        if host_val is not None:
            payload["hostname"] = validate_ingress_segment(host_val, "hostname")
        if tid_val is not None:
            payload["tenant_id"] = self._validate_u64(tid_val, "tenant_id", non_zero=True)

        resp = self._request("POST", "/v1/ingress/certs", json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/ingress/certs")
        return CertificateMetadata.from_dict(parsed)

    def store_wildcard_cert(
        self,
        cert_chain_pem: str,
        private_key: str,
        *,
        expires_at_unix_ms: int | None = None,
    ) -> CertificateMetadata:
        """Store a platform wildcard TLS certificate (`POST /internal/v1/ingress/wildcard-certs`)."""
        return self.store_cert(
            cert_chain_pem,
            private_key,
            is_wildcard=True,
            expires_at_unix_ms=expires_at_unix_ms,
        )

    def list_wildcard_certs(self) -> CertificateList:
        """List stored platform wildcard TLS certificates (`GET /internal/v1/ingress/wildcard-certs`)."""
        resp = self._internal_request("GET", "/internal/v1/ingress/wildcard-certs")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from GET /internal/v1/ingress/wildcard-certs"
            )
        return CertificateList.from_dict(parsed, default_tenant_id=0)

    def get_wildcard_cert(self, cert_id: str) -> CertificateMetadata:
        """Fetch metadata for one platform wildcard TLS certificate (`GET /internal/v1/ingress/wildcard-certs/<cert_id>`)."""
        cid = validate_cert_id(cert_id)
        resp = self._internal_request("GET", f"/internal/v1/ingress/wildcard-certs/{cid}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from GET /internal/v1/ingress/wildcard-certs/<id>"
            )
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
        cert_id: str,
        *,
        tenant_id: int | None = None,
    ) -> CertificateMetadata:
        """Fetch metadata for one stored ingress TLS certificate (`GET /v1/ingress/certs/<cert_id>`)."""
        cid = validate_cert_id(cert_id)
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
    # Internal Control-Plane Routes (`/internal/v1/*` & Workflow Runner)
    # ------------------------------------------------------------------

    def get_function_status(self, name: str, *, tenant_id: int | None = None) -> FunctionStatus:
        """Fetch per-revision replica counts and last queue sample (`GET /internal/v1/functions/<name>/status`)."""
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(
            f"/internal/v1/functions/{seg}/status", tenant_id, allow_zero=True
        )
        resp = self._internal_request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/functions/<name>/status")
        return FunctionStatus.from_dict(parsed)

    def list_internal_functions(self) -> FunctionPoolList:
        """List all function pools across tenants (`GET /internal/v1/functions`, admin-only)."""
        resp = self._internal_request("GET", "/internal/v1/functions")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/functions")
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
        """Admin-only replica scaling (`POST /internal/v1/functions/scale`)."""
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
        resp = self._internal_request("POST", "/internal/v1/functions/scale", json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /internal/v1/functions/scale")
        return ScaleFunctionResponse.from_dict(parsed)

    def list_internal_cron_triggers(self, *, tenant_id: int | None = None) -> CronTriggerList:
        """Admin-only discovery listing cron triggers (`GET /internal/v1/triggers/cron[?tenant_id=...]`)."""
        path = self._with_optional_tenant_query("/internal/v1/triggers/cron", tenant_id)
        resp = self._internal_request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/triggers/cron")
        return CronTriggerList.from_dict(parsed)

    def list_internal_workflows(self, *, tenant_id: int | None = None) -> WorkflowListResponse:
        """List workflows across tenants (`GET /internal/v1/workflows`, admin-only)."""
        tid = _validate_non_zero_tenant_id(tenant_id)
        path = _append_tenant_query("/internal/v1/workflows", tid)
        resp = self._internal_request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /internal/v1/workflows")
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
        """Claim runner ownership for a workflow run (`POST /internal/v1/workflows/<name>/runs/<run_id>/runner`)."""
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
            f"/internal/v1/workflows/{validated_name}/runs/{validated_run_id}/runner",
            tid,
        )
        resp = self._internal_request("POST", path, json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from POST /internal/v1/workflows/<name>/runs/<id>/runner"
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
        """Record or advance a durable step checkpoint (`POST /internal/v1/workflows/<name>/runs/<run_id>/steps/<step_key>`)."""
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
            f"/internal/v1/workflows/{validated_name}/runs/{validated_run_id}/steps/{validated_step_key}",
            tid,
        )
        resp = self._internal_request("POST", path, json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from POST /internal/v1/workflows/<name>/runs/<id>/steps/<key>"
            )
        return WorkflowStepCheckpointResponse.from_dict(parsed)


__all__ = [
    "AdminClient",
    "RegistryClient",
    "VersionInfo",
    "WorkerInfo",
    "FunctionStatus",
    "TierQuotaConfig",
    "ShardQuotaUsage",
    "TierQuotaUsage",
    "TenantQuotaSnapshot",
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
