"""Low-level client for the rvisor control plane: `RVRP` v2 for the sandbox lifecycle when an
RPC URL is configured (`RVISOR_RPC_URL` or an `rvrp://` URL), HTTP/1.1 API v1 for the rest."""

from __future__ import annotations

import json
import os
import secrets
import time
from typing import Any, Mapping, Sequence
import urllib.parse

from .billing import (
    BillingLedgerResponse,
    BillingUsageSummary,
    validate_billing_time_range,
)
from .buckets import CloudBucketMount
from .secrets import (
    PutSecretRequest,
    SecretListResponse,
    SecretMetadata,
    SecretMount,
    SecretMountMode,
    validate_secret_name,
)

from .console import CONSOLE_PROTOCOL, ConsoleSession, SandboxOutput
from .errors import (
    ApiError,
    ConfigurationError,
    ExecBusyError,
    ExecFailedError,
    ExecLimitError,
    ExecTimeoutError,
    NotFoundError,
    RevisionConflictError,
    SandboxNotRunningError,
    RvisorTimeoutError,
    TransportError,
    TunnelConflictError,
    TunnelGenerationConflictError,
    TunnelLimitError,
    TunnelNotTokenAuthError,
    UnsupportedOperationError,
)
from .exec_handle import (
    ExecHandle,
    ExecStarted,
    build_exec_start_payload,
)
from .fs import SandboxFs
from .groups import (
    DeleteJobGroupResponse,
    GpuAffinitySpec,
    GroupFateSharing,
    GroupLocality,
    GroupPlacementMode,
    JobGroupInfo,
    JobGroupListResponse,
    build_create_job_group_payload,
    validate_group_id,
)
from .rpc import ENV_RPC_URL, RpcTransport, is_rpc_url, resolve_rpc_url
from .transport import HttpTransport, RawHttpResponse, StreamHttpResponse
from .types import (
    AcmeChallenge,
    AliasBinding,
    AliasListResponse,
    ApiKeyMetadata,
    AttachTargetKind,
    AttachTicket,
    AttachTicketKind,
    CertificateList,
    CertificateMetadata,
    CreateMode,
    CronTrigger,
    CronTriggerList,
    CustomDomainRecord,
    DeleteAliasResponse,
    DeleteCronTriggerResponse,
    DeleteFunctionPoolResponse,
    DeleteIngressRouteResponse,
    DeletedResponse,
    DEFAULT_EXEC_TIMEOUT_MS,
    DeleteTunnelResponse,
    ExecResult,
    FunctionAdmission,
    FunctionPool,
    FunctionPoolList,
    FunctionQueueSample,
    FunctionStatus,
    GpuConstraint,
    GuestArch,
    GuestOs,
    HealthStatus,
    IngressLookupResponse,
    IngressRouteRecord,
    IssuedApiKey,
    IssuedServiceToken,
    JobRuntime,
    JobTier,
    MAX_CRON_EXPR_LEN,
    MAX_CRON_TARGET_LEN,
    MAX_EXEC_TIMEOUT_MS,
    MAX_SCALE_WINDOW_MS,
    MIN_DISK_MIB,
    MIN_RAM_MIB,
    PreemptionOutcome,
    PublicQuotaSnapshot,
    RetireFunctionRevisionResponse,
    RevokedServiceToken,
    SandboxInfo,
    SandboxList,
    ScaleFunctionResponse,
    SchedulingConstraints,
    ServiceAuthMode,
    ServiceTokenList,
    Snapshot,
    SnapshotMode,
    StoreCertificateRequest,
    TenantQuotaSnapshot,
    TenantRecord,
    TerminateOutcome,
    TerminateResponse,
    TunnelAuth,
    TunnelCurrent,
    TunnelGenerationCurrent,
    TunnelInfo,
    TunnelList,
    VERSION_ENDPOINT_PATH,
    VersionInfo,
    WorkerInfo,
    X_RVISOR_BINARY_VERSION_HEADER,
    parse_kv_lines,
    validate_cron_id,
    validate_cron_trigger_name,
    validate_digest,
    validate_function_name,
    validate_ingress_segment,
    validate_job_id,
    validate_path_segment,
    validate_regions,
    validate_request_id,
    validate_snapshot_id,
    validate_tunnel_id,
    validate_tunnel_port,
)
from .ids import format_job_id
from .workflows import WorkflowsMixin

_UNSET: Any = object()
# Covers API overhead around exec, by the names in `crates/rvisor-infra-api/src`: locate_worker
# wait (`DEFAULT_WAIT_TIMEOUT_MS` = 10 s, `routes.rs`) + worker connect/write
# (`DEFAULT_WORKER_RPC_TIMEOUT` = 5 s each, `lib.rs`) + `worker_read_timeout` margin
# (`DEFAULT_WORKER_RPC_TIMEOUT` = 5 s + `WORKER_EXEC_BUDGET_MARGIN` = 10 s, `exec.rs`) = 35 s;
# plus `SNAPSHOT_RPC_TIMEOUT` (45 s, `routes.rs`) = 80 s when `snapshot` is set.
_EXEC_READ_TIMEOUT_MARGIN_S = 40.0
_EXEC_SNAPSHOT_READ_TIMEOUT_MARGIN_S = 60.0
_SANDBOX_NOT_RUNNING_CODES = frozenset(
    {
        "sandbox_exited",
        "sandbox_stopped",
        "sandbox_paused",
        "sandbox_not_ready",
        "job_not_placed",
        "worker_job_not_found",
        "stale_placement",
        "not_running",
    }
)


def _exec_read_timeout(
    client_timeout: float,
    timeout_ms: int | None,
    snapshot: bool,
) -> float:
    effective_ms = DEFAULT_EXEC_TIMEOUT_MS if timeout_ms is None else timeout_ms
    margin = _EXEC_READ_TIMEOUT_MARGIN_S + (
        _EXEC_SNAPSHOT_READ_TIMEOUT_MARGIN_S if snapshot else 0.0
    )
    return max(client_timeout, effective_ms / 1000.0 + margin)


def _parse_ascii_uint(raw: str | None) -> int | None:
    if raw is None:
        return None
    if raw and raw.isascii() and raw.isdigit():
        return int(raw)
    return None


ENV_API_URL_KEYS = (
    "RVISOR_API_URL",
    "RVISOR_GATEWAY_URL",
    "RVISOR_PLATFORM_GATEWAY_URL",
)
ENV_API_KEY = "RVISOR_API_KEY"
ENV_API_KEY_FILE = "RVISOR_API_KEY_FILE"
DEFAULT_TERMINATE_GRACE_MS = 5000


def resolve_api_url(url: str | None = None, env: Mapping[str, str] | None = None) -> str:
    """Resolve the API URL from an explicit argument or canonical environment variables
    (falling back to `RVISOR_RPC_URL` when no HTTP API URL is set)."""
    if url is not None and url.strip():
        return url.strip()
    source = os.environ if env is None else env
    for key in ENV_API_URL_KEYS:
        val = source.get(key, "").strip()
        if val:
            return val
    rpc = resolve_rpc_url(source)
    if rpc:
        return rpc
    raise ConfigurationError(
        "rvisor API URL is not configured; set RVISOR_API_URL or RVISOR_RPC_URL (or pass url=...)"
    )


def resolve_api_key(api_key: str | None = None, env: Mapping[str, str] | None = None) -> str | None:
    """Resolve an optional Bearer API key: argument, `RVISOR_API_KEY`, then `RVISOR_API_KEY_FILE`."""
    if api_key is not None:
        trimmed = api_key.strip()
        return trimmed or None
    source = os.environ if env is None else env
    val = source.get(ENV_API_KEY, "").strip()
    if val:
        return val
    path = source.get(ENV_API_KEY_FILE, "").strip()
    if not path:
        return None
    try:
        with open(path, "r", encoding="utf-8") as fh:
            key = fh.read().strip()
    except OSError as exc:
        raise ConfigurationError(f"cannot read API key file {path!r}: {exc}") from exc
    if not key or any(ch.isspace() for ch in key):
        raise ConfigurationError(f"API key file {path!r} must hold one key without whitespace")
    return key


def generate_request_id() -> str:
    """Generate a random 32-hex-character (16-byte) idempotency request ID."""
    return secrets.token_hex(16)


class Client(WorkflowsMixin):
    """Control-plane client implementing the Issue #4 contract over HTTP/1.1 and `RVRP` v2.

    An explicit `url` replaces both `RVISOR_API_URL` and `RVISOR_RPC_URL` (an `rvrp://` /
    `rvrps://` `url` talks RVRP only); pass `rpc_url=` alongside an HTTP `url` to use both.
    """

    def __init__(
        self,
        url: str | None = None,
        *,
        api_key: str | None = None,
        timeout: float = 30.0,
        pool_size: int = 16,
        keep_alive: bool = True,
        rpc_url: str | None = None,
        rpc_ca_cert: str | None = None,
        rpc_server_name: str | None = None,
    ) -> None:
        explicit = url is not None and bool(url.strip())
        resolved_url = resolve_api_url(url)
        if not explicit and rpc_url is None and not is_rpc_url(resolved_url):
            rpc_url = resolve_rpc_url()
        if is_rpc_url(resolved_url):
            http_url, rpc_url = None, resolved_url
        else:
            http_url = resolved_url
        resolved_key = resolve_api_key(api_key)
        if resolved_key is not None and any(ch in resolved_key for ch in ("\r", "\n", "\x00")):
            raise ConfigurationError("API key contains illegal control characters")

        self._api_key = resolved_key
        self._transport = (
            HttpTransport(http_url, timeout=timeout, pool_size=pool_size, keep_alive=keep_alive)
            if http_url
            else None
        )
        self._rpc = (
            RpcTransport(
                rpc_url,
                api_key=resolved_key,
                timeout=timeout,
                ca_cert=rpc_ca_cert,
                server_name=rpc_server_name,
            )
            if rpc_url
            else None
        )

    @classmethod
    def from_env(
        cls,
        *,
        timeout: float = 30.0,
        pool_size: int = 16,
        keep_alive: bool = True,
    ) -> Client:
        return cls(
            url=None,
            api_key=None,
            timeout=timeout,
            pool_size=pool_size,
            keep_alive=keep_alive,
        )

    @property
    def base_url(self) -> str:
        if self._transport is not None:
            return self._transport.base_url
        return self._rpc.url if self._rpc is not None else ""

    @property
    def rpc_url(self) -> str | None:
        """The `rvrp://` / `rvrps://` URL serving sandbox lifecycle calls, if any."""
        return self._rpc.url if self._rpc is not None else None

    def close(self) -> None:
        if self._transport is not None:
            self._transport.close()
        if self._rpc is not None:
            self._rpc.close()

    def _require_rpc(self) -> RpcTransport:
        if self._rpc is None:
            raise ConfigurationError(
                f"this call needs an RVRP endpoint ({ENV_RPC_URL} or an rvrp:// url)"
            )
        return self._rpc

    def ping(self) -> float:
        """Send an `RVRP` keepalive `PING`; returns the round-trip time in seconds."""
        return self._require_rpc().ping()

    def __enter__(self) -> Client:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _base_headers(
        self,
        *,
        has_json_body: bool = False,
        extra: Mapping[str, str] | None = None,
    ) -> dict[str, str]:
        headers: dict[str, str] = {"Accept": "application/json"}
        if has_json_body:
            headers["Content-Type"] = "application/json"
        if self._api_key is not None:
            headers["Authorization"] = f"Bearer {self._api_key}"
        if extra:
            headers.update(extra)
        return headers

    def _request(
        self,
        method: str,
        path: str,
        *,
        json_body: Mapping[str, Any] | None = None,
        extra_headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
        idempotent: bool | None = None,
        retry_on_fresh: bool = False,
        is_exec: bool = False,
    ) -> RawHttpResponse:
        if self._transport is None:
            raise ConfigurationError(
                f"{method} {path} needs an HTTP API URL (RVISOR_API_URL); "
                f"this client only has RVRP endpoint {self.base_url}"
            )
        body_bytes: bytes | None = None
        if json_body is not None:
            body_bytes = json.dumps(json_body, separators=(",", ":")).encode("utf-8")
        resp = self._transport.request(
            method,
            path,
            body=body_bytes,
            headers=self._base_headers(
                has_json_body=body_bytes is not None,
                extra=extra_headers,
            ),
            timeout=timeout,
            idempotent=idempotent,
            retry_on_fresh=retry_on_fresh,
        )
        if not (200 <= resp.status < 300):
            self._raise_api_error(resp, path=path, is_exec=is_exec)
        return resp

    def _request_raw(
        self,
        method: str,
        path: str,
        *,
        body: bytes | None = None,
        extra_headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
        idempotent: bool | None = None,
        retry_on_fresh: bool = False,
        is_exec: bool = False,
    ) -> RawHttpResponse:
        if self._transport is None:
            raise ConfigurationError(
                f"{method} {path} needs an HTTP API URL (RVISOR_API_URL); "
                f"this client only has RVRP endpoint {self.base_url}"
            )
        resp = self._transport.request(
            method,
            path,
            body=body,
            headers=self._base_headers(
                has_json_body=False,
                extra=extra_headers,
            ),
            timeout=timeout,
            idempotent=idempotent,
            retry_on_fresh=retry_on_fresh,
        )
        if not (200 <= resp.status < 300):
            self._raise_api_error(resp, path=path, is_exec=is_exec)
        return resp

    def _open_stream(
        self,
        method: str,
        path: str,
        *,
        body: bytes | None = None,
        extra_headers: Mapping[str, str] | None = None,
        timeout: float | None = None,
        is_exec: bool = False,
    ) -> StreamHttpResponse:
        if self._transport is None:
            raise ConfigurationError(
                f"{method} {path} needs an HTTP API URL (RVISOR_API_URL); "
                f"this client only has RVRP endpoint {self.base_url}"
            )
        result = self._transport.open_stream(
            method,
            path,
            body=body,
            headers=self._base_headers(
                has_json_body=False,
                extra=extra_headers,
            ),
            timeout=timeout,
        )
        if isinstance(result, RawHttpResponse):
            self._raise_api_error(result, path=path, is_exec=is_exec)
            raise TransportError(f"unexpected HTTP {result.status} on stream {method} {path}")
        return result

    @staticmethod
    def _decode_text(resp: RawHttpResponse) -> str:
        return resp.body.decode("utf-8", errors="replace")

    @staticmethod
    def _try_parse_json(resp: RawHttpResponse) -> Any | None:
        try:
            text = resp.body.decode("utf-8", errors="strict").strip()
        except UnicodeDecodeError as exc:
            raise TransportError(f"non-UTF-8 bytes in HTTP {resp.status} response: {exc}") from exc
        if not text:
            return None
        content_type = (resp.header("content-type") or "").lower()
        if "json" in content_type or text.startswith("{") or text.startswith("["):
            try:
                return json.loads(text)
            except json.JSONDecodeError as exc:
                raise TransportError(f"invalid JSON in HTTP {resp.status} response: {exc}") from exc
        return None

    @staticmethod
    def _extract_conflict_current_revision(
        payload: Mapping[str, Any] | None,
        message: str,
    ) -> int | None:
        u64_max = 0xFFFF_FFFF_FFFF_FFFF
        if payload is not None:
            for key in ("current_revision", "actual_revision", "revision"):
                val = payload.get(key)
                if not isinstance(val, bool) and isinstance(val, int) and 1 <= val <= u64_max:
                    return val
        for marker in ("current revision is ", "revision is "):
            idx = message.find(marker)
            if idx != -1:
                rest = message[idx + len(marker) :]
                end = 0
                while end < len(rest) and rest[end].isascii() and rest[end].isdigit():
                    end += 1
                if 0 < end <= 20 and (end == len(rest) or not (rest[end].isalnum() or rest[end] == "_")):
                    parsed = int(rest[:end])
                    if 1 <= parsed <= u64_max:
                        return parsed
        return None

    @classmethod
    def _raise_api_error(
        cls, resp: RawHttpResponse, *, path: str = "", is_exec: bool = False
    ) -> None:
        raw_text = cls._decode_text(resp).strip()
        code: str | None = None
        message = raw_text or resp.reason
        timeout_ms: int | None = None
        payload_dict: dict[str, Any] | None = None
        if raw_text.startswith("{"):
            try:
                payload = json.loads(raw_text)
                if isinstance(payload, dict):
                    payload_dict = payload
                    if isinstance(payload.get("error"), str):
                        code = payload["error"]
                    elif isinstance(payload.get("code"), str):
                        code = payload["code"]
                    if isinstance(payload.get("message"), str):
                        message = payload["message"]
                    elif isinstance(payload.get("detail"), str):
                        message = payload["detail"]
                    elif code:
                        message = code
                    raw_timeout = payload.get("timeout_ms")
                    if (
                        isinstance(raw_timeout, int)
                        and not isinstance(raw_timeout, bool)
                        and raw_timeout >= 0
                    ):
                        timeout_ms = raw_timeout
            except json.JSONDecodeError:
                pass
        elif "=" in raw_text:
            kv = parse_kv_lines(raw_text)
            code = kv.get("error")
            message = kv.get("message", raw_text)
            timeout_ms = _parse_ascii_uint(kv.get("timeout_ms"))

        # Match by structured `error.code` first, then fall back to HTTP status.
        if code == "exec_timeout":
            raise ExecTimeoutError(
                resp.status,
                message,
                code=code,
                body=raw_text,
                timeout_ms=timeout_ms,
            )
        if code in _SANDBOX_NOT_RUNNING_CODES:
            raise SandboxNotRunningError(resp.status, message, code=code, body=raw_text)
        if code == "exec_limit" or (is_exec and code == "payload_too_large"):
            raise ExecLimitError(resp.status, message, code=code, body=raw_text)
        # The API reuses `exec_failed` on HTTP 500 for unexpected errnos; only 422 means
        # the guest could not start the command.
        if code == "exec_failed" and resp.status == 422:
            raise ExecFailedError(resp.status, message, code=code, body=raw_text)
        raw_retry_after = resp.header("retry-after")
        retry_after_s = _parse_ascii_uint(
            raw_retry_after.strip() if raw_retry_after is not None else None
        )
        if code == "exec_busy":
            raise ExecBusyError(
                resp.status,
                message,
                code=code,
                body=raw_text,
                retry_after_s=retry_after_s,
            )

        if resp.status == 404:
            raise NotFoundError(resp.status, message, code=code, body=raw_text)
        if resp.status == 409 and code == "revision_conflict":
            cur_rev = cls._extract_conflict_current_revision(payload_dict, message)
            raise RevisionConflictError(
                resp.status,
                message,
                code=code,
                body=raw_text,
                current_revision=cur_rev,
            )
        if resp.status == 409 and code == "tunnel_conflict":
            raw_current = payload_dict.get("current") if payload_dict is not None else None
            if not isinstance(raw_current, Mapping):
                raise ValueError("HTTP 409 tunnel_conflict response missing 'current' object")
            current = TunnelCurrent.from_dict(raw_current)
            raise TunnelConflictError(
                resp.status,
                message,
                current=current,
                code=code,
                body=raw_text,
            )
        if resp.status == 409 and code == "tunnel_generation_conflict":
            raw_current = payload_dict.get("current") if payload_dict is not None else None
            if not isinstance(raw_current, Mapping):
                raise ValueError(
                    "HTTP 409 tunnel_generation_conflict response missing 'current' object"
                )
            current = TunnelGenerationCurrent.from_dict(raw_current)
            raise TunnelGenerationConflictError(
                resp.status,
                message,
                current=current,
                code=code,
                body=raw_text,
            )
        if resp.status == 409 and code == "tunnel_not_token_auth":
            raise TunnelNotTokenAuthError(resp.status, message, code=code, body=raw_text)
        if resp.status == 409 and code == "too_many_tunnels":
            raise TunnelLimitError(resp.status, message, code=code, body=raw_text)
        if is_exec and resp.status == 413:
            raise ExecLimitError(resp.status, message, code=code, body=raw_text)
        if resp.status == 501:
            raise UnsupportedOperationError(resp.status, message, code=code, body=raw_text)
        raise ApiError(resp.status, message, code=code, body=raw_text, retry_after_s=retry_after_s)

    def health(self) -> HealthStatus:
        """Call `GET /healthz` (an RVRP `PING` when the client has no HTTP endpoint)."""
        if self._transport is None:
            self.ping()
            return HealthStatus(status="ok")
        resp = self._request("GET", "/healthz")
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict) and "status" in parsed:
            return HealthStatus(status=str(parsed["status"]))
        text = self._decode_text(resp).strip()
        if "=" in text:
            kv = parse_kv_lines(text)
            if "status" in kv:
                return HealthStatus(status=kv["status"])
        return HealthStatus(status=text or "ok")

    def quotas(self) -> PublicQuotaSnapshot:
        """Fetch public workspace quotas (`GET /v1/quotas`)."""
        resp = self._request("GET", "/v1/quotas")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/quotas")
        return PublicQuotaSnapshot.from_dict(parsed)

    def issue_attach_ticket(
        self,
        job_id: str,
        *,
        kind: str | AttachTicketKind = AttachTicketKind.PTY,
        offset: int = 0,
        kill_on_close: bool = False,
    ) -> AttachTicket:
        """Mint a direct interactive attach ticket via `POST /v1/sandboxes/<id>/attach-ticket`."""
        jid = validate_job_id(job_id)
        kind_enum = AttachTicketKind.coerce(kind)
        if isinstance(offset, bool) or not isinstance(offset, int) or offset < 0:
            raise ValueError(f"offset must be a non-negative integer, got {offset!r}")
        if not isinstance(kill_on_close, bool):
            raise ValueError(f"kill_on_close must be a bool, got {kill_on_close!r}")

        payload = {
            "kind": kind_enum.value,
            "offset": offset,
            "kill_on_close": kill_on_close,
        }
        resp = self._request("POST", f"/v1/sandboxes/{jid}/attach-ticket", json_body=payload)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /attach-ticket")
        try:
            return AttachTicket.from_dict(parsed)
        except ValueError as exc:
            raise TransportError(f"invalid attach-ticket response: {exc}") from exc

    def create_sandbox(
        self,
        *,
        idempotency_key: str | None = None,
        runtime: str | JobRuntime | None = None,
        spec_digest: str | None = None,
        image: str | None = None,
        command: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        tty: bool | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        within_ms: int | None = None,
        preemption_outcome: str | PreemptionOutcome | None = None,
        deadline_unix_ms: int | None = None,
        wait: bool | None = None,
        wait_timeout_ms: int | None = None,
        constraints: SchedulingConstraints | None = None,
        arch: str | GuestArch | None = None,
        os: str | GuestOs | None = None,
        cpu_caps: Sequence[str] | None = None,
        cpu_perf: float | None = None,
        cpu_class: str | None = None,
        gpu: GpuConstraint | None = None,
        region: str | None = None,
        regions: Sequence[str] | None = None,
        region_fallback: bool | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        disk_mib: int | None = None,
        sensitive: bool | None = None,
        idle_timeout_ms: int | None = None,
        auto_pause: bool | None = None,
        auto_resume: bool | None = None,
        egress_secrets: Sequence[SecretMount] | None = None,
        env_secrets: Sequence[str | SecretMount] | None = None,
        bucket_mounts: Sequence[CloudBucketMount] | None = None,
    ) -> SandboxInfo:
        """Cold-create a sandbox via `POST /v1/sandboxes` or `RVRP`."""
        idem_key = idempotency_key if idempotency_key is not None else generate_request_id()
        runtime_enum: JobRuntime | None = None
        if runtime is not None:
            if not isinstance(runtime, (str, JobRuntime)):
                raise ValueError(
                    f"invalid runtime {runtime!r} (expected 'rvisor', 'vivid', or 'bare')"
                )
            runtime_enum = JobRuntime.coerce(runtime)
            if runtime_enum not in (JobRuntime.RVISOR, JobRuntime.BARE, JobRuntime.VIVID):
                raise ValueError(
                    f"unsupported sandbox runtime {runtime_enum.value!r} (expected 'rvisor', 'vivid', or 'bare')"
                )
        tier_enum = JobTier.coerce(tier)
        po_enum: PreemptionOutcome | None = (
            PreemptionOutcome.coerce(preemption_outcome)
            if preemption_outcome is not None
            else None
        )

        if within_ms is not None:
            if (
                not isinstance(within_ms, int)
                or isinstance(within_ms, bool)
                or within_ms <= 0
                or within_ms > 0xFFFF_FFFF_FFFF_FFFF
            ):
                raise ValueError(
                    f"within_ms must be a positive u64 integer (1..2^64-1), got {within_ms!r}"
                )
            if tier_enum != JobTier.BATCH:
                raise ValueError(
                    f"within_ms is only valid when tier is 'batch' (got tier={tier_enum.value!r})"
                )

        if spec_digest is not None and runtime_enum != JobRuntime.BARE:
            raise ValueError("`spec_digest` is only supported when runtime='bare'")

        inline_spec = command is not None or env is not None or tty is not None
        if inline_spec:
            if not image or not str(image).strip():
                raise ValueError("image is required when command, env, or tty is set")

        has_constraint_kwargs = any(
            v is not None
            for v in (
                arch,
                os,
                cpu_caps,
                cpu_perf,
                cpu_class,
                gpu,
                region,
                vcpus_limit,
                ram_mib_limit,
                disk_mib,
                sensitive,
            )
        )
        if constraints is not None and (has_constraint_kwargs or vcpus is not None or ram_mib is not None):
            raise ValueError(
                "cannot specify both 'constraints' and individual scheduling constraint keyword arguments"
            )
        effective_constraints: SchedulingConstraints | None = constraints
        if effective_constraints is not None and not isinstance(
            effective_constraints, SchedulingConstraints
        ):
            raise ValueError(
                f"constraints must be a SchedulingConstraints instance, got {effective_constraints!r}"
            )
        if has_constraint_kwargs:
            effective_constraints = SchedulingConstraints(
                arch=arch,
                os=GuestOs.LINUX if os is None else os,
                cpu_caps=() if cpu_caps is None else cpu_caps,
                cpu_perf=cpu_perf,
                cpu_class=cpu_class,
                gpu=gpu,
                region=region,
                vcpus=0.125 if vcpus is None else vcpus,
                vcpus_limit=vcpus_limit,
                ram_mib=MIN_RAM_MIB if ram_mib is None else ram_mib,
                ram_mib_limit=ram_mib_limit,
                disk_mib=MIN_DISK_MIB if disk_mib is None else disk_mib,
                sensitive=False if sensitive is None else sensitive,
            )
        constraint_payload: dict[str, Any] | None = None
        if effective_constraints is not None:
            constraint_payload = effective_constraints.to_payload_fields()

        validated_regions: list[str] | None = None
        if regions is not None:
            validated_regions = validate_regions(regions)

        # RVRP CreateSandbox path (only when no HTTP-only options are set).
        if (
            self._rpc is not None
            and runtime_enum in (None, JobRuntime.RVISOR)
            and image is None
            and deadline_unix_ms is None
            and not inline_spec
            and within_ms is None
            and effective_constraints is None
            and wait_timeout_ms is None
            and not validated_regions
            and region_fallback is None
            and idle_timeout_ms is None
            and auto_pause is None
            and auto_resume is None
            and egress_secrets is None
            and env_secrets is None
            and bucket_mounts is None
            and tier_enum in (JobTier.ON_DEMAND, JobTier.SPOT, JobTier.BATCH)
        ):
            rpc_cpu_millis = round(float(vcpus) * 1000) if vcpus is not None else None
            return self._rpc.create_sandbox(
                request_id=idem_key,
                spec_digest=None,
                image_digest=None,
                tier=tier_enum,
                preemption_outcome=po_enum or PreemptionOutcome.MOVE,
                cpu_millis=rpc_cpu_millis,
                memory_mib=int(ram_mib) if ram_mib is not None else None,
                wait=wait,
                name=None,
            )
        payload: dict[str, Any] = {
            "tier": tier_enum.value,
        }
        if po_enum is not None:
            payload["preemption_outcome"] = po_enum.value
        if runtime_enum is not None:
            payload["runtime"] = runtime_enum.value
        if spec_digest is not None:
            payload["spec_digest"] = validate_digest(spec_digest, "spec_digest")
        if image is not None:
            payload["image"] = str(image)
        if command is not None:
            if isinstance(command, (str, bytes)):
                raise ValueError("command must be a sequence of strings, not a bare string/bytes")
            payload["command"] = [str(a) for a in command]
        if env is not None:
            payload["env"] = {str(k): str(v) for k, v in env.items()}
        if tty is not None:
            payload["tty"] = bool(tty)
        if deadline_unix_ms is not None:
            payload["deadline_unix_ms"] = int(deadline_unix_ms)
        if within_ms is not None:
            payload["within_ms"] = int(within_ms)
        if wait is not None:
            payload["wait"] = bool(wait)
        if wait_timeout_ms is not None:
            payload["wait_timeout_ms"] = self._validate_u64(wait_timeout_ms, "wait_timeout_ms")
        if idle_timeout_ms is not None:
            payload["idle_timeout_ms"] = self._validate_u64(idle_timeout_ms, "idle_timeout_ms")
        if auto_pause is not None:
            if not isinstance(auto_pause, bool):
                raise ValueError(f"auto_pause must be a bool, got {auto_pause!r}")
            payload["auto_pause"] = auto_pause
        if auto_resume is not None:
            if not isinstance(auto_resume, bool):
                raise ValueError(f"auto_resume must be a bool, got {auto_resume!r}")
            payload["auto_resume"] = auto_resume
        if egress_secrets is not None:
            if isinstance(egress_secrets, (str, bytes)):
                raise ValueError("egress_secrets must be a sequence of SecretMount")
            serialized_egress: list[dict[str, Any]] = []
            for item in egress_secrets:
                if not isinstance(item, SecretMount):
                    raise ValueError(f"egress_secrets entry must be SecretMount, got {item!r}")
                if item.mode != SecretMountMode.EGRESS:
                    raise ValueError(
                        f"egress_secrets entry must use mode='egress', got {item.mode!r}"
                    )
                serialized_egress.append(item.to_dict())
            payload["egress_secrets"] = serialized_egress
        if env_secrets is not None:
            if isinstance(env_secrets, (str, bytes)):
                raise ValueError("env_secrets must be a sequence of secret names")
            serialized_env: list[str] = []
            for item in env_secrets:
                if isinstance(item, SecretMount):
                    item.validate()
                    if item.mode != SecretMountMode.ENV:
                        raise ValueError(
                            f"env_secrets SecretMount must use mode='env', got {item.mode!r}"
                        )
                    if item.env_var is not None:
                        raise ValueError(
                            "env_secrets accepts secret names only; explicit env_var overrides are not supported by the API"
                        )
                    serialized_env.append(item.name)
                else:
                    serialized_env.append(validate_secret_name(item))
            payload["env_secrets"] = serialized_env
        if bucket_mounts is not None:
            if isinstance(bucket_mounts, (str, bytes)):
                raise ValueError("bucket_mounts must be a sequence of CloudBucketMount")
            serialized_buckets: list[dict[str, Any]] = []
            for mount in bucket_mounts:
                if not isinstance(mount, CloudBucketMount):
                    raise ValueError(f"bucket_mounts entry must be CloudBucketMount, got {mount!r}")
                serialized_buckets.append(mount.to_dict())
            payload["bucket_mounts"] = serialized_buckets
        if constraint_payload is not None:
            payload.update(constraint_payload)
        else:
            if vcpus is not None:
                if isinstance(vcpus, bool) or not isinstance(vcpus, (int, float)) or float(vcpus) <= 0:
                    raise ValueError(f"vcpus must be a positive number, got {vcpus!r}")
                payload["vcpus"] = float(vcpus)
            if ram_mib is not None:
                payload["ram_mib"] = self._validate_u32(ram_mib, "ram_mib", non_zero=True)
        if validated_regions:
            payload["regions"] = validated_regions
        if region_fallback is not None:
            payload["region_fallback"] = bool(region_fallback)

        path = "/v1/sandboxes?wait=false" if wait is False else "/v1/sandboxes"
        resp = self._request(
            "POST",
            path,
            json_body=payload,
            extra_headers={"Idempotency-Key": idem_key},
            idempotent=True,
        )
        return self._parse_sandbox_response(resp)

    def clone_sandbox(
        self,
        snapshot_id: str,
        *,
        idempotency_key: str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        wait: bool | None = None,
        wait_timeout_ms: int | None = None,
        constraints: SchedulingConstraints | None = None,
    ) -> SandboxInfo:
        """Clone a new sandbox from a snapshot (`POST /v1/snapshots/<snap_id>/clone`)."""
        snap_id = validate_snapshot_id(snapshot_id, "snapshot_id")
        idem_key = idempotency_key if idempotency_key is not None else generate_request_id()
        tier_enum = JobTier.coerce(tier)
        payload: dict[str, Any] = {"tier": tier_enum.value}
        if preemption_outcome is not None:
            payload["preemption_outcome"] = PreemptionOutcome.coerce(preemption_outcome).value
        if wait is not None:
            payload["wait"] = bool(wait)
        if wait_timeout_ms is not None:
            payload["wait_timeout_ms"] = self._validate_u64(wait_timeout_ms, "wait_timeout_ms")
        if constraints is not None:
            if any(x is not None for x in (vcpus, vcpus_limit, ram_mib, ram_mib_limit)):
                raise ValueError("cannot combine `constraints` with vcpus/ram_mib kwargs")
            payload.update(constraints.to_payload_fields())
        else:
            if vcpus is not None:
                if isinstance(vcpus, bool) or not isinstance(vcpus, (int, float)) or float(vcpus) <= 0:
                    raise ValueError(f"vcpus must be a positive number, got {vcpus!r}")
                payload["vcpus"] = float(vcpus)
            if vcpus_limit is not None:
                if isinstance(vcpus_limit, bool) or not isinstance(vcpus_limit, (int, float)) or float(vcpus_limit) <= 0:
                    raise ValueError(f"vcpus_limit must be a positive number, got {vcpus_limit!r}")
                payload["vcpus_limit"] = float(vcpus_limit)
            if ram_mib is not None:
                payload["ram_mib"] = self._validate_u32(ram_mib, "ram_mib", non_zero=True)
            if ram_mib_limit is not None:
                payload["ram_mib_limit"] = self._validate_u32(ram_mib_limit, "ram_mib_limit", non_zero=True)
        resp = self._request(
            "POST",
            f"/v1/snapshots/{snap_id}/clone",
            json_body=payload,
            extra_headers={"Idempotency-Key": idem_key},
            idempotent=True,
        )
        return self._parse_sandbox_response(resp)

    def resume_sandbox(
        self,
        job_id: str,
        *,
        snapshot_id: str | None = None,
        idempotency_key: str | None = None,
        wait: bool | None = None,
        wait_timeout_ms: int | None = None,
    ) -> SandboxInfo:
        """Resume a stopped sandbox keeping its `job_id` (`POST /v1/sandboxes/<id>/resume`)."""
        jid = validate_job_id(job_id)
        idem_key = idempotency_key if idempotency_key is not None else generate_request_id()
        if self._rpc is not None and snapshot_id is None and wait_timeout_ms is None:
            if jid != format_job_id(0, 0):
                return self._rpc.restore_sandbox(
                    request_id=idem_key,
                    manifest_digest=None,
                    mode=CreateMode.RESUME,
                    job_id=jid,
                    tier=JobTier.ON_DEMAND,
                    preemption_outcome=PreemptionOutcome.MOVE,
                    cpu_millis=None,
                    memory_mib=None,
                    wait=wait,
                    name=None,
                )
        payload: dict[str, Any] = {}
        if snapshot_id is not None:
            payload["snapshot_id"] = validate_snapshot_id(snapshot_id, "snapshot_id")
        if wait is not None:
            payload["wait"] = bool(wait)
        if wait_timeout_ms is not None:
            payload["wait_timeout_ms"] = self._validate_u64(wait_timeout_ms, "wait_timeout_ms")
        resp = self._request(
            "POST",
            f"/v1/sandboxes/{jid}/resume",
            json_body=payload,
            extra_headers={"Idempotency-Key": idem_key},
            idempotent=True,
        )
        return self._parse_sandbox_response(resp)

    def get_sandbox(self, job_id: str) -> SandboxInfo:
        """Inspect a sandbox via `GET /v1/sandboxes/<job_id>`."""
        jid = validate_job_id(job_id)
        if self._rpc is not None:
            return self._rpc.get_sandbox(jid)
        resp = self._request("GET", f"/v1/sandboxes/{jid}")
        return self._parse_sandbox_response(resp)

    def delete_sandbox(self, job_id: str) -> DeletedResponse:
        """Delete a sandbox via `DELETE /v1/sandboxes/<job_id>`."""
        jid = validate_job_id(job_id)
        resp = self._request("DELETE", f"/v1/sandboxes/{jid}", idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/sandboxes/<id>")
        return DeletedResponse.from_dict(parsed)

    def list_sandboxes(
        self,
        *,
        cursor: str | None = None,
        limit: int | None = None,
        after: int | None = None,
        state: str | None = None,
    ) -> SandboxList:
        """List sandboxes via `GET /v1/sandboxes` with optional cursor pagination and filtering."""
        if self._rpc is not None and cursor is None and limit is None and after is None and state is None:
            return SandboxList(sandboxes=tuple(self._rpc.list_sandboxes()))
        params: list[str] = []
        if cursor is not None:
            params.append(f"cursor={validate_path_segment(cursor, 'cursor')}")
        if limit is not None:
            params.append(f"limit={self._validate_u32(limit, 'limit', non_zero=True)}")
        if after is not None:
            params.append(f"after={self._validate_u64(after, 'after')}")
        if state is not None:
            params.append(f"state={validate_path_segment(state, 'state')}")
        path = "/v1/sandboxes" + (f"?{'&'.join(params)}" if params else "")
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if parsed is None:
            return SandboxList(sandboxes=())
        if isinstance(parsed, list):
            return SandboxList(sandboxes=tuple(SandboxInfo.from_dict(item) for item in parsed))
        if isinstance(parsed, dict) and isinstance(parsed.get("sandboxes"), list):
            return SandboxList.from_dict(parsed)
        raise TransportError("unexpected JSON structure from GET /v1/sandboxes")

    def terminate_sandbox(
        self,
        job_id: str,
        *,
        grace: float | None = None,
        grace_ms: int | None = None,
    ) -> TerminateResponse:
        """Terminate a sandbox via `POST /v1/sandboxes/<id>/terminate`."""
        jid = validate_job_id(job_id)
        if grace is not None and grace_ms is not None:
            raise ValueError("pass either `grace` (seconds) or `grace_ms`, not both")
        eff_grace_ms = (
            max(0, round(float(grace) * 1000.0))
            if grace is not None
            else (int(grace_ms) if grace_ms is not None else None)
        )
        if self._rpc is not None:
            rpc_grace = DEFAULT_TERMINATE_GRACE_MS if eff_grace_ms is None else eff_grace_ms
            return self._rpc.terminate_sandbox(jid, max(0, rpc_grace))
        body: dict[str, Any] | None = None
        if eff_grace_ms is not None:
            body = {"grace_ms": eff_grace_ms}
        resp = self._request(
            "POST",
            f"/v1/sandboxes/{jid}/terminate",
            json_body=body,
            idempotent=True,
        )
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict):
            return TerminateResponse.from_dict(parsed, fallback_job_id=jid)
        text = self._decode_text(resp).strip()
        if not text:
            return TerminateResponse(job_id=jid, status=TerminateOutcome.DELIVERED)
        return TerminateResponse.from_kv_text(text, fallback_job_id=jid)

    def attach_console(
        self,
        job_id: str,
        *,
        offset: int = 0,
        kill_on_close: bool = False,
        heartbeat_timeout: float | None = None,
    ) -> ConsoleSession:
        """`GET /v1/sandboxes/<id>/attach`, upgraded to `rvisor-console/1`, on its own connection.

        `kill_on_close` asks the server to terminate the sandbox when the stream ends without
        an exit. A sandbox without a console or not yet placed answers `409`; a busy or
        restarting worker `503` (retryable). `heartbeat_timeout`: see `ConsoleSession`.
        """
        jid = validate_job_id(job_id)
        off = self._validate_u64(offset, "offset")
        path = f"/v1/sandboxes/{jid}/attach?offset={off}&kill_on_close={int(bool(kill_on_close))}"
        if self._transport is None:
            raise ConfigurationError(
                f"console attach needs an HTTP API URL (RVISOR_API_URL); "
                f"this client only has RVRP endpoint {self.base_url}"
            )
        headers = {"Authorization": f"Bearer {self._api_key}"} if self._api_key is not None else None
        result = self._transport.upgrade(path, CONSOLE_PROTOCOL, headers=headers)
        if isinstance(result, RawHttpResponse):
            if 200 <= result.status < 300:
                raise TransportError(f"HTTP {result.status} instead of switching protocols")
            self._raise_api_error(result)
        sock, rest = result  # type: ignore[misc]
        return ConsoleSession(sock, rest, heartbeat_timeout=heartbeat_timeout)

    def sandbox_logs(self, job_id: str, *, offset: int = 0) -> SandboxOutput:
        """`GET /v1/sandboxes/<id>/logs`: what the sandbox wrote from `offset`, while it
        runs and after it exits, for as long as the worker remembers it."""
        jid = validate_job_id(job_id)
        off = self._validate_u64(offset, "offset")
        resp = self._request(
            "GET",
            f"/v1/sandboxes/{jid}/logs?offset={off}",
            extra_headers={"Accept": "application/octet-stream"},
        )

        def header_int(name: str, default: int) -> int:
            try:
                return int((resp.header(name) or "").strip())
            except ValueError:
                return default

        start = header_int("x-rvisor-output-offset", off)
        return SandboxOutput(
            offset=start,
            next=header_int("x-rvisor-output-next", start + len(resp.body)),
            data=resp.body,
        )

    def wait_for_exit(
        self,
        job_id: str,
        *,
        timeout: float | None = 30.0,
        poll_interval: float = 0.05,
        wait_through_blackout: bool = False,
    ) -> SandboxInfo:
        """Poll `GET /v1/sandboxes/<id>` until the sandbox reaches a terminal state
        (`exited`, `failed`, `missing`), or enters `region_blackout` when
        `wait_through_blackout` is `False`."""
        jid = validate_job_id(job_id)
        if timeout is not None and timeout < 0:
            raise ValueError(f"timeout must be non-negative, got {timeout!r}")
        deadline = None if timeout is None else (time.monotonic() + float(timeout))
        sleep_s = max(0.005, float(poll_interval))
        while True:
            info = self.get_sandbox(jid)
            if info.is_terminal or (info.is_region_blackout and not wait_through_blackout):
                return info
            if deadline is not None:
                remaining = deadline - time.monotonic()
                if remaining <= 0.0:
                    raise RvisorTimeoutError(
                        f"timed out after {timeout}s waiting for sandbox {jid} to exit (state={info.state})"
                    )
                time.sleep(min(sleep_s, remaining))
            else:
                time.sleep(sleep_s)

    def exec_sandbox(
        self,
        job_id: str,
        cmd: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout_ms: int | None = None,
        snapshot: bool = False,
    ) -> ExecResult:
        """Run a command inside a sandbox via `POST /v1/sandboxes/<id>/exec` (M2+, never retried).

        `timeout_ms`, when set, must be an `int` in `1..=3_600_000` (defaults server-side to
        60 s). The HTTP read timeout for this call is `max(client_timeout, resolved_timeout + 40 s)`
        (`+ 60 s` more when `snapshot=True`). Raises `ExecTimeoutError` (`408 exec_timeout`),
        `SandboxNotRunningError` (`409` not-running/placement codes), `ExecLimitError`
        (`exec_limit`, `payload_too_large`, or `413`), `ExecFailedError` (`422 exec_failed`),
        `ExecBusyError` (`503 exec_busy`, exposing `retry_after_s`), or
        `UnsupportedOperationError` (`501`).
        """
        jid = validate_job_id(job_id)
        if isinstance(cmd, (str, bytes)):
            raise TypeError("exec cmd must be a sequence of argv strings, not a bare string/bytes")
        cmd_list = [str(part) for part in cmd]
        if not cmd_list:
            raise ValueError("exec cmd must not be empty")
        if timeout_ms is not None:
            if (
                not isinstance(timeout_ms, int)
                or isinstance(timeout_ms, bool)
                or timeout_ms < 1
                or timeout_ms > MAX_EXEC_TIMEOUT_MS
            ):
                raise ValueError(
                    f"timeout_ms must be an integer between 1 and {MAX_EXEC_TIMEOUT_MS}, got {timeout_ms!r}"
                )
        use_snapshot = bool(snapshot)
        payload: dict[str, Any] = {
            "command": cmd_list,
            "env": {str(k): str(v) for k, v in (env or {}).items()},
            "workdir": workdir,
            "timeout_ms": timeout_ms,
            "snapshot": use_snapshot,
        }
        client_timeout = self._transport.timeout if self._transport is not None else 30.0
        req_timeout = _exec_read_timeout(client_timeout, timeout_ms, use_snapshot)
        resp = self._request(
            "POST",
            f"/v1/sandboxes/{jid}/exec",
            json_body=payload,
            timeout=req_timeout,
            idempotent=False,
            is_exec=True,
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/sandboxes/<id>/exec")
        return ExecResult.from_dict(parsed)

    def snapshot_sandbox(
        self,
        job_id: str,
        *,
        mode: str | SnapshotMode = SnapshotMode.STOP,
    ) -> Snapshot:
        """Snapshot a sandbox via `RVRP` `SnapshotSandbox` (for `fork`/`stop`) or `POST /v1/sandboxes/<id>/snapshot`."""
        jid = validate_job_id(job_id)
        mode_enum = SnapshotMode.coerce(mode)
        if self._rpc is not None:
            if mode_enum in (SnapshotMode.FORK, SnapshotMode.STOP):
                return self._rpc.snapshot_sandbox(jid, mode=mode_enum)
            if self._transport is None:
                raise UnsupportedOperationError(
                    501,
                    f"rvrp:SnapshotSandbox: snapshot mode '{mode_enum.value}' is not supported over RVRP",
                    code="unimplemented",
                )
        resp = self._request(
            "POST",
            f"/v1/sandboxes/{jid}/snapshot",
            json_body={"mode": mode_enum.value},
            idempotent=False,
        )
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict):
            return Snapshot.from_dict(parsed, source_job_id=jid, mode=mode_enum)
        kv = parse_kv_lines(self._decode_text(resp))
        if kv:
            return Snapshot.from_dict(kv, source_job_id=jid, mode=mode_enum)
        raise TransportError("expected JSON object from POST /v1/sandboxes/<id>/snapshot")

    def delete_snapshot(
        self,
        snapshot_id: str,
        *,
        tenant_id: int | None = None,
    ) -> DeletedResponse:
        """Delete a snapshot (`DELETE /v1/snapshots/<snap_id>`)."""
        snap_id = validate_snapshot_id(snapshot_id, "snapshot_id")
        path = f"/v1/snapshots/{snap_id}"
        if tenant_id is not None:
            tid = self._validate_u64(tenant_id, "tenant_id", non_zero=False)
            path = f"{path}?tenant_id={tid}"
        resp = self._request("DELETE", path, idempotent=True)
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict):
            return DeletedResponse.from_dict(parsed)
        raise TransportError("expected JSON object from DELETE /v1/snapshots/<snap_id>")

    def fork_sandbox(
        self,
        job_id: str,
        *,
        idempotency_key: str | None = None,
        tier: str | JobTier | None = None,
        preemption_outcome: str | PreemptionOutcome | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        wait: bool | None = None,
        wait_timeout_ms: int | None = None,
    ) -> SandboxInfo:
        """Fork a sandbox via `POST /v1/sandboxes/<id>/fork`."""
        jid = validate_job_id(job_id)
        idem_key = idempotency_key if idempotency_key is not None else generate_request_id()
        payload: dict[str, Any] = {}
        if tier is not None:
            payload["tier"] = JobTier.coerce(tier).value
        if preemption_outcome is not None:
            payload["preemption_outcome"] = PreemptionOutcome.coerce(preemption_outcome).value
        if vcpus is not None:
            if isinstance(vcpus, bool) or not isinstance(vcpus, (int, float)) or float(vcpus) <= 0:
                raise ValueError(f"vcpus must be a positive number, got {vcpus!r}")
            payload["vcpus"] = float(vcpus)
        if vcpus_limit is not None:
            if isinstance(vcpus_limit, bool) or not isinstance(vcpus_limit, (int, float)) or float(vcpus_limit) <= 0:
                raise ValueError(f"vcpus_limit must be a positive number, got {vcpus_limit!r}")
            payload["vcpus_limit"] = float(vcpus_limit)
        if ram_mib is not None:
            payload["ram_mib"] = self._validate_u32(ram_mib, "ram_mib", non_zero=True)
        if ram_mib_limit is not None:
            payload["ram_mib_limit"] = self._validate_u32(ram_mib_limit, "ram_mib_limit", non_zero=True)
        if wait is not None:
            payload["wait"] = bool(wait)
        if wait_timeout_ms is not None:
            payload["wait_timeout_ms"] = self._validate_u64(wait_timeout_ms, "wait_timeout_ms")
        resp = self._request(
            "POST",
            f"/v1/sandboxes/{jid}/fork",
            json_body=payload,
            extra_headers={"Idempotency-Key": idem_key},
            idempotent=True,
        )
        return self._parse_sandbox_response(resp)

    @staticmethod
    def _validate_u64(value: int, field_name: str, *, non_zero: bool = False) -> int:
        if (
            not isinstance(value, int)
            or isinstance(value, bool)
            or value < (1 if non_zero else 0)
            or value > 0xFFFF_FFFF_FFFF_FFFF
        ):
            bound = "1..2^64-1" if non_zero else "0..2^64-1"
            raise ValueError(f"{field_name} must be a u64 integer ({bound}), got {value!r}")
        return value

    @staticmethod
    def _validate_u32(value: int, field_name: str, *, non_zero: bool = False) -> int:
        if (
            not isinstance(value, int)
            or isinstance(value, bool)
            or value < (1 if non_zero else 0)
            or value > 0xFFFF_FFFF
        ):
            bound = "1..2^32-1" if non_zero else "0..2^32-1"
            raise ValueError(f"{field_name} must be a u32 integer ({bound}), got {value!r}")
        return value

    def _with_optional_tenant_query(
        self, path: str, tenant_id: int | None, *, allow_zero: bool = False
    ) -> str:
        if tenant_id is None:
            return path
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=not allow_zero)
        return f"{path}?tenant_id={tid}"

    # ------------------------------------------------------------------
    # Function Pools (`/v1/functions*`)
    # ------------------------------------------------------------------

    @staticmethod
    def _validate_non_empty_no_ctrl(value: str, field_name: str, *, max_len: int | None = None) -> str:
        if not isinstance(value, str):
            raise ValueError(f"{field_name} must be a str, got {type(value).__name__}")
        if any(ord(c) < 0x20 or ord(c) == 0x7F for c in value):
            raise ValueError(f"{field_name} must not contain control characters")
        if max_len is not None and len(value.encode("utf-8")) > max_len:
            raise ValueError(f"{field_name} must be at most {max_len} bytes")
        trimmed = value.strip()
        if not trimmed:
            raise ValueError(f"{field_name} must not be empty")
        return trimmed

    @staticmethod
    def _validate_cron_expr(expr: str) -> str:
        if not isinstance(expr, str):
            raise ValueError(f"expr must be a str, got {type(expr).__name__}")
        if len(expr.encode("utf-8")) > MAX_CRON_EXPR_LEN:
            raise ValueError(f"cron expression must be at most {MAX_CRON_EXPR_LEN} bytes")
        trimmed = expr.strip()
        if not trimmed:
            raise ValueError("cron expression must not be empty")
        if any(ord(c) < 0x20 or ord(c) >= 0x7F for c in trimmed):
            raise ValueError("cron expression must contain only printable ASCII characters")
        fields = [f for f in trimmed.split(" ") if f]
        if len(fields) != 5:
            raise ValueError(
                f"cron expression must have exactly 5 fields (minute hour dom month dow), got {len(fields)}"
            )
        return trimmed

    def create_function(
        self,
        name: str,
        *,
        image: str | None = None,
        spec_digest: str | None = None,
        command: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        tenant_id: int | None = None,
        vcpus: float | None = None,
        ram_mib: int | None = None,
        tier: str | JobTier | None = None,
        runtime: str | JobRuntime | None = None,
        target_concurrency: int | None = None,
        max_concurrency: int | None = None,
        min_replicas: int | None = None,
        max_replicas: int | None = None,
        buffer_replicas: int | None = None,
        scaleup_window_ms: int | None = None,
        scaledown_window_ms: int | None = None,
        stale_after_ms: int | None = None,
        queue_age_target_ms: int | None = None,
        max_queued: int | None = None,
    ) -> FunctionPool:
        """Create a tenant-scoped function pool (`POST /v1/functions`).

        The API auto-provisions the revision's queue (`fn/<name>/rev/1`) and injects
        `RVISOR_FUNCTION_QUEUE` into replica specs. With `command` (and optionally `env`)
        the API composes the replica's cold-boot spec from `image`.
        """
        validated_name = validate_function_name(name)
        if image is None and spec_digest is None:
            raise ValueError("at least one of `image` or `spec_digest` is required")

        payload: dict[str, Any] = {
            "name": validated_name,
            **self._inline_function_spec(image, spec_digest, command, env),
        }
        if image is not None:
            payload["image"] = self._validate_non_empty_no_ctrl(image, "image")
        if spec_digest is not None:
            payload["spec_digest"] = self._validate_non_empty_no_ctrl(spec_digest, "spec_digest")
        if tenant_id is not None:
            payload["tenant_id"] = self._validate_u64(tenant_id, "tenant_id")
        if vcpus is not None:
            if isinstance(vcpus, bool) or not isinstance(vcpus, (int, float)) or float(vcpus) <= 0:
                raise ValueError(f"vcpus must be a positive number, got {vcpus!r}")
            payload["vcpus"] = float(vcpus)
        if ram_mib is not None:
            payload["ram_mib"] = self._validate_u32(ram_mib, "ram_mib", non_zero=True)
        if tier is not None:
            payload["tier"] = JobTier.coerce(tier).value
        if runtime is not None:
            rt = JobRuntime.coerce(runtime)
            if rt not in (JobRuntime.RVISOR, JobRuntime.BARE):
                raise ValueError(f"unsupported function runtime {rt.value!r} (expected 'rvisor' or 'bare')")
            payload["runtime"] = rt.value
        if target_concurrency is not None:
            payload["target_concurrency"] = self._validate_u32(
                target_concurrency, "target_concurrency", non_zero=True
            )
        if max_concurrency is not None:
            payload["max_concurrency"] = self._validate_u32(
                max_concurrency, "max_concurrency", non_zero=True
            )
        if (
            target_concurrency is not None
            and max_concurrency is not None
            and payload["max_concurrency"] < payload["target_concurrency"]
        ):
            raise ValueError("max_concurrency must be >= target_concurrency")
        if min_replicas is not None:
            payload["min_replicas"] = self._validate_u32(min_replicas, "min_replicas")
        if max_replicas is not None:
            payload["max_replicas"] = self._validate_u32(max_replicas, "max_replicas")
        if (
            min_replicas is not None
            and max_replicas is not None
            and payload["min_replicas"] > payload["max_replicas"]
        ):
            raise ValueError("min_replicas must be <= max_replicas")
        if buffer_replicas is not None:
            payload["buffer_replicas"] = self._validate_u32(buffer_replicas, "buffer_replicas")
        if scaleup_window_ms is not None:
            val = self._validate_u64(scaleup_window_ms, "scaleup_window_ms")
            if val > MAX_SCALE_WINDOW_MS:
                raise ValueError(f"scaleup_window_ms must be <= {MAX_SCALE_WINDOW_MS}")
            payload["scaleup_window_ms"] = val
        if scaledown_window_ms is not None:
            val = self._validate_u64(scaledown_window_ms, "scaledown_window_ms")
            if val > MAX_SCALE_WINDOW_MS:
                raise ValueError(f"scaledown_window_ms must be <= {MAX_SCALE_WINDOW_MS}")
            payload["scaledown_window_ms"] = val
        if stale_after_ms is not None:
            payload["stale_after_ms"] = self._validate_u64(
                stale_after_ms, "stale_after_ms", non_zero=True
            )
        if queue_age_target_ms is not None:
            payload["queue_age_target_ms"] = self._validate_u64(
                queue_age_target_ms, "queue_age_target_ms", non_zero=True
            )
        if max_queued is not None:
            payload["max_queued"] = self._validate_u64(max_queued, "max_queued", non_zero=True)

        resp = self._request("POST", "/v1/functions", json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/functions")
        return self._require_public_function_pool(FunctionPool.from_dict(parsed))

    @staticmethod
    def _inline_function_spec(image: Any, spec_digest: Any, command: Any, env: Any) -> dict[str, Any]:
        """`command` and `env` of a function create or update, checked as the API checks them."""
        if command is None and env is None:
            return {}
        if not isinstance(image, str) or isinstance(spec_digest, str):
            raise ValueError("`command` and `env` go with `image` and without `spec_digest`")
        if command is None or isinstance(command, (str, bytes)) or not command or not all(isinstance(a, str) for a in command):
            raise ValueError("`command` must be the command the replica runs, as a sequence of strings")
        out: dict[str, Any] = {"command": list(command)}
        if env is not None:
            if not isinstance(env, Mapping) or not all(isinstance(k, str) and isinstance(v, str) for k, v in env.items()):
                raise ValueError("`env` must map names to string values")
            out["env"] = dict(env)
        return out

    @staticmethod
    def _require_public_function_pool(pool: FunctionPool) -> FunctionPool:
        if pool.revisions is None:
            raise ValueError("public function pool response missing 'revisions'")
        return pool

    @staticmethod
    def _require_internal_function_pool(pool: FunctionPool) -> FunctionPool:
        if pool.current is None:
            raise ValueError("internal function pool row missing 'current'")
        return pool

    def list_functions(self, *, tenant_id: int | None = None) -> FunctionPoolList:
        """List function pools visible to the caller (`GET /v1/functions[?tenant_id=...]`)."""
        path = self._with_optional_tenant_query("/v1/functions", tenant_id, allow_zero=True)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/functions")
        out = FunctionPoolList.from_dict(parsed)
        for fn in out.functions:
            self._require_public_function_pool(fn)
        return out

    def get_function(self, name: str, *, tenant_id: int | None = None) -> FunctionPool:
        """Fetch one function pool (`GET /v1/functions/<name>[?tenant_id=...]`)."""
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(f"/v1/functions/{seg}", tenant_id, allow_zero=True)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/functions/<name>")
        return self._require_public_function_pool(FunctionPool.from_dict(parsed))

    def update_function(
        self,
        name: str,
        *,
        image: str | None = _UNSET,
        spec_digest: str | None = _UNSET,
        command: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        expected_revision: int | None = None,
        vcpus: float | None = None,
        ram_mib: int | None = None,
        tier: str | JobTier | None = None,
        target_concurrency: int | None = None,
        max_concurrency: int | None = None,
        min_replicas: int | None = None,
        max_replicas: int | None = None,
        buffer_replicas: int | None = None,
        scaleup_window_ms: int | None = None,
        scaledown_window_ms: int | None = None,
        stale_after_ms: int | None = None,
        queue_age_target_ms: int | None = _UNSET,
        max_queued: int | None = _UNSET,
        tenant_id: int | None = None,
    ) -> FunctionPool:
        """Atomically patch a function pool (`PATCH /v1/functions/<name>[?tenant_id=...]`).

        Pass ``image=None``, ``spec_digest=None``, ``queue_age_target_ms=None``, or
        ``max_queued=None`` to explicitly clear those optional fields with JSON ``null``.
        Raises ``RevisionConflictError`` on HTTP 409 when ``expected_revision`` does not
        match the server's current revision.
        """
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(f"/v1/functions/{seg}", tenant_id, allow_zero=True)

        payload: dict[str, Any] = self._inline_function_spec(
            None if image is _UNSET else image, None if spec_digest is _UNSET else spec_digest, command, env
        )
        if image is not _UNSET:
            payload["image"] = (
                None if image is None else self._validate_non_empty_no_ctrl(image, "image")
            )
        if spec_digest is not _UNSET:
            payload["spec_digest"] = (
                None
                if spec_digest is None
                else self._validate_non_empty_no_ctrl(spec_digest, "spec_digest")
            )
        if expected_revision is not None:
            payload["expected_revision"] = self._validate_u64(
                expected_revision, "expected_revision"
            )
        if vcpus is not None:
            if isinstance(vcpus, bool) or not isinstance(vcpus, (int, float)) or float(vcpus) <= 0:
                raise ValueError(f"vcpus must be a positive number, got {vcpus!r}")
            payload["vcpus"] = float(vcpus)
        if ram_mib is not None:
            payload["ram_mib"] = self._validate_u32(ram_mib, "ram_mib", non_zero=True)
        if tier is not None:
            payload["tier"] = JobTier.coerce(tier).value
        if target_concurrency is not None:
            payload["target_concurrency"] = self._validate_u32(
                target_concurrency, "target_concurrency", non_zero=True
            )
        if max_concurrency is not None:
            payload["max_concurrency"] = self._validate_u32(
                max_concurrency, "max_concurrency", non_zero=True
            )
        if (
            target_concurrency is not None
            and max_concurrency is not None
            and payload["max_concurrency"] < payload["target_concurrency"]
        ):
            raise ValueError("max_concurrency must be >= target_concurrency")
        if min_replicas is not None:
            payload["min_replicas"] = self._validate_u32(min_replicas, "min_replicas")
        if max_replicas is not None:
            payload["max_replicas"] = self._validate_u32(max_replicas, "max_replicas")
        if (
            min_replicas is not None
            and max_replicas is not None
            and payload["min_replicas"] > payload["max_replicas"]
        ):
            raise ValueError("min_replicas must be <= max_replicas")
        if buffer_replicas is not None:
            payload["buffer_replicas"] = self._validate_u32(buffer_replicas, "buffer_replicas")
        if scaleup_window_ms is not None:
            val = self._validate_u64(scaleup_window_ms, "scaleup_window_ms")
            if val > MAX_SCALE_WINDOW_MS:
                raise ValueError(f"scaleup_window_ms must be <= {MAX_SCALE_WINDOW_MS}")
            payload["scaleup_window_ms"] = val
        if scaledown_window_ms is not None:
            val = self._validate_u64(scaledown_window_ms, "scaledown_window_ms")
            if val > MAX_SCALE_WINDOW_MS:
                raise ValueError(f"scaledown_window_ms must be <= {MAX_SCALE_WINDOW_MS}")
            payload["scaledown_window_ms"] = val
        if stale_after_ms is not None:
            payload["stale_after_ms"] = self._validate_u64(
                stale_after_ms, "stale_after_ms", non_zero=True
            )
        if queue_age_target_ms is not _UNSET:
            payload["queue_age_target_ms"] = (
                None
                if queue_age_target_ms is None
                else self._validate_u64(queue_age_target_ms, "queue_age_target_ms", non_zero=True)
            )
        if max_queued is not _UNSET:
            payload["max_queued"] = (
                None
                if max_queued is None
                else self._validate_u64(max_queued, "max_queued", non_zero=True)
            )

        resp = self._request("PATCH", path, json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PATCH /v1/functions/<name>")
        return self._require_public_function_pool(FunctionPool.from_dict(parsed))

    def admit_function(self, name: str, *, count: int = 1, tenant_id: int | None = None) -> FunctionAdmission:
        """Ask to send `count` calls to a function (`POST /v1/functions/<name>/admissions`).

        The answer names the revision and the queue to push to. With no replica ready or
        starting, the API starts the first one. `429 queue_full` and
        `503 replica_spawn_exhausted` are raised as `ApiError` with `retry_after_s`.
        """
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(f"/v1/functions/{seg}/admissions", tenant_id, allow_zero=True)
        payload = {"count": self._validate_u32(count, "count", non_zero=True)}
        resp = self._request("POST", path, json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/functions/<name>/admissions")
        return FunctionAdmission.from_dict(parsed)

    def rollback_function(
        self,
        name: str,
        revision: int,
        *,
        tenant_id: int | None = None,
    ) -> FunctionPool:
        """Roll a function pool back to a retained revision (`POST /v1/functions/<name>/rollback`)."""
        seg = validate_path_segment(name, "name")
        rev = self._validate_u64(revision, "revision", non_zero=True)
        path = self._with_optional_tenant_query(
            f"/v1/functions/{seg}/rollback", tenant_id, allow_zero=True
        )
        resp = self._request("POST", path, json_body={"revision": rev}, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/functions/<name>/rollback")
        return self._require_public_function_pool(FunctionPool.from_dict(parsed))

    def retire_function_revision(
        self,
        name: str,
        revision: int,
        *,
        tenant_id: int | None = None,
    ) -> RetireFunctionRevisionResponse:
        """Retire a non-current retained revision (`DELETE /v1/functions/<name>/revisions/<rev>`).

        Not retried by the client on socket drop: a retry after an unheard success returns
        HTTP 404, which reads as if the revision never existed.
        """
        seg = validate_path_segment(name, "name")
        rev = self._validate_u64(revision, "revision", non_zero=True)
        path = self._with_optional_tenant_query(
            f"/v1/functions/{seg}/revisions/{rev}", tenant_id, allow_zero=True
        )
        resp = self._request("DELETE", path, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from DELETE /v1/functions/<name>/revisions/<revision>"
            )
        return RetireFunctionRevisionResponse.from_dict(parsed)

    def delete_function(
        self,
        name: str,
        *,
        tenant_id: int | None = None,
    ) -> DeleteFunctionPoolResponse:
        """Delete a function pool (`DELETE /v1/functions/<name>[?tenant_id=...]`)."""
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(f"/v1/functions/{seg}", tenant_id, allow_zero=True)
        resp = self._request("DELETE", path, idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/functions/<name>")
        return DeleteFunctionPoolResponse.from_dict(parsed)

    # ------------------------------------------------------------------
    # Cron Triggers (`/v1/triggers/cron*`, `/internal/v1/triggers/cron`)
    # ------------------------------------------------------------------

    def create_cron_trigger(
        self,
        name: str,
        expr: str,
        *,
        target_function: str | None = None,
        target_image: str | None = None,
        spec_digest: str | None = None,
        command: Sequence[str] | None = None,
        at_least_once: bool | None = None,
        cancel_existing_run: bool | None = None,
        enabled: bool | None = None,
        tenant_id: int | None = None,
    ) -> CronTrigger:
        """Create a tenant-scoped cron trigger (`POST /v1/triggers/cron`)."""
        validated_name = validate_cron_trigger_name(name)
        validated_expr = self._validate_cron_expr(expr)
        if target_function is None and target_image is None and spec_digest is None:
            raise ValueError(
                "at least one of `target_function`, `target_image`, or `spec_digest` must be specified"
            )

        payload: dict[str, Any] = {
            "name": validated_name,
            "expr": validated_expr,
        }
        if target_function is not None:
            payload["target_function"] = self._validate_non_empty_no_ctrl(
                target_function, "target_function", max_len=MAX_CRON_TARGET_LEN
            )
        if target_image is not None:
            payload["target_image"] = self._validate_non_empty_no_ctrl(
                target_image, "target_image", max_len=MAX_CRON_TARGET_LEN
            )
        if spec_digest is not None:
            payload["spec_digest"] = self._validate_non_empty_no_ctrl(
                spec_digest, "spec_digest", max_len=MAX_CRON_TARGET_LEN
            )
        if command is not None:
            if isinstance(command, (str, bytes)) or not command or not all(isinstance(c, str) for c in command):
                raise ValueError("`command` must be a non-empty sequence of strings")
            payload["command"] = list(command)
        if at_least_once is not None:
            if not isinstance(at_least_once, bool):
                raise ValueError("at_least_once must be a bool")
            payload["at_least_once"] = at_least_once
        if cancel_existing_run is not None:
            if not isinstance(cancel_existing_run, bool):
                raise ValueError("cancel_existing_run must be a bool")
            payload["cancel_existing_run"] = cancel_existing_run
        if enabled is not None:
            if not isinstance(enabled, bool):
                raise ValueError("enabled must be a bool")
            payload["enabled"] = enabled
        if tenant_id is not None:
            payload["tenant_id"] = self._validate_u64(tenant_id, "tenant_id", non_zero=True)

        resp = self._request("POST", "/v1/triggers/cron", json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/triggers/cron")
        return CronTrigger.from_dict(parsed)

    def list_cron_triggers(self, *, tenant_id: int | None = None) -> CronTriggerList:
        """List cron triggers visible to the caller (`GET /v1/triggers/cron[?tenant_id=...]`)."""
        path = self._with_optional_tenant_query("/v1/triggers/cron", tenant_id)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/triggers/cron")
        return CronTriggerList.from_dict(parsed)

    def get_cron_trigger(self, trigger_id: str, *, tenant_id: int | None = None) -> CronTrigger:
        """Fetch one cron trigger (`GET /v1/triggers/cron/<id>[?tenant_id=...]`)."""
        cid = validate_cron_id(trigger_id, "trigger_id")
        path = self._with_optional_tenant_query(f"/v1/triggers/cron/{cid}", tenant_id)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/triggers/cron/<id>")
        return CronTrigger.from_dict(parsed)

    def update_cron_trigger(
        self,
        trigger_id: str,
        *,
        expr: str | None = None,
        target_function: str | None = _UNSET,
        target_image: str | None = _UNSET,
        spec_digest: str | None = _UNSET,
        at_least_once: bool | None = None,
        cancel_existing_run: bool | None = None,
        enabled: bool | None = None,
        tenant_id: int | None = None,
    ) -> CronTrigger:
        """Atomically patch a cron trigger (`PATCH /v1/triggers/cron/<id>[?tenant_id=...]`).

        Pass ``target_function=None``, ``target_image=None``, or ``spec_digest=None`` to explicitly
        clear those optional fields with JSON ``null``.
        """
        cid = validate_cron_id(trigger_id, "trigger_id")
        path = self._with_optional_tenant_query(f"/v1/triggers/cron/{cid}", tenant_id)

        payload: dict[str, Any] = {}
        if expr is not None:
            payload["expr"] = self._validate_cron_expr(expr)
        if target_function is not _UNSET:
            payload["target_function"] = (
                None
                if target_function is None
                else self._validate_non_empty_no_ctrl(
                    target_function, "target_function", max_len=MAX_CRON_TARGET_LEN
                )
            )
        if target_image is not _UNSET:
            payload["target_image"] = (
                None
                if target_image is None
                else self._validate_non_empty_no_ctrl(
                    target_image, "target_image", max_len=MAX_CRON_TARGET_LEN
                )
            )
        if spec_digest is not _UNSET:
            payload["spec_digest"] = (
                None
                if spec_digest is None
                else self._validate_non_empty_no_ctrl(
                    spec_digest, "spec_digest", max_len=MAX_CRON_TARGET_LEN
                )
            )
        if at_least_once is not None:
            if not isinstance(at_least_once, bool):
                raise ValueError("at_least_once must be a bool")
            payload["at_least_once"] = at_least_once
        if cancel_existing_run is not None:
            if not isinstance(cancel_existing_run, bool):
                raise ValueError("cancel_existing_run must be a bool")
            payload["cancel_existing_run"] = cancel_existing_run
        if enabled is not None:
            if not isinstance(enabled, bool):
                raise ValueError("enabled must be a bool")
            payload["enabled"] = enabled

        resp = self._request("PATCH", path, json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PATCH /v1/triggers/cron/<id>")
        return CronTrigger.from_dict(parsed)

    def delete_cron_trigger(
        self,
        trigger_id: str,
        *,
        tenant_id: int | None = None,
    ) -> DeleteCronTriggerResponse:
        """Delete a cron trigger (`DELETE /v1/triggers/cron/<id>[?tenant_id=...]`)."""
        cid = validate_cron_id(trigger_id, "trigger_id")
        path = self._with_optional_tenant_query(f"/v1/triggers/cron/{cid}", tenant_id)
        resp = self._request("DELETE", path, idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/triggers/cron/<id>")
        return DeleteCronTriggerResponse.from_dict(parsed)

    # ------------------------------------------------------------------
    # Sandbox Tunnels (`/v1/sandboxes/<id>/tunnels*`)
    # ------------------------------------------------------------------

    def create_tunnel(
        self,
        job_id: str,
        port: int,
        *,
        auth: str | TunnelAuth = TunnelAuth.TOKEN,
    ) -> TunnelInfo:
        """Get or create a tunnel on `<job_id>:<port>` (`PUT /v1/sandboxes/<id>/tunnels/<port>`)."""
        jid = validate_job_id(job_id)
        validated_port = validate_tunnel_port(port)
        validated_auth = TunnelAuth.coerce(auth)
        path = f"/v1/sandboxes/{jid}/tunnels/{validated_port}"
        resp = self._request(
            "PUT",
            path,
            json_body={"auth": validated_auth.value},
            idempotent=True,
            retry_on_fresh=True,
        )
        if resp.status not in (200, 201):
            raise TransportError(
                f"unexpected HTTP {resp.status} from PUT /v1/sandboxes/<id>/tunnels/<port>"
            )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PUT /v1/sandboxes/<id>/tunnels/<port>")
        info = TunnelInfo.from_dict(parsed)
        if info.port != validated_port:
            raise ValueError(
                f"tunnel response port {info.port} does not match requested port {validated_port}"
            )
        if info.auth != validated_auth:
            raise ValueError(
                f"tunnel response auth {info.auth.value!r} does not match requested auth {validated_auth.value!r}"
            )
        return info

    def list_tunnels(self, job_id: str) -> TunnelList:
        """List active tunnels for `<job_id>` (`GET /v1/sandboxes/<id>/tunnels`)."""
        jid = validate_job_id(job_id)
        path = f"/v1/sandboxes/{jid}/tunnels"
        resp = self._request("GET", path, idempotent=True, retry_on_fresh=True)
        if resp.status != 200:
            raise TransportError(
                f"unexpected HTTP {resp.status} from GET /v1/sandboxes/<id>/tunnels"
            )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/sandboxes/<id>/tunnels")
        return TunnelList.from_dict(parsed)

    def get_tunnel(self, job_id: str, port: int) -> TunnelInfo:
        """Fetch one active tunnel (`GET /v1/sandboxes/<id>/tunnels/<port>`)."""
        jid = validate_job_id(job_id)
        validated_port = validate_tunnel_port(port)
        path = f"/v1/sandboxes/{jid}/tunnels/{validated_port}"
        resp = self._request("GET", path, idempotent=True, retry_on_fresh=True)
        if resp.status != 200:
            raise TransportError(
                f"unexpected HTTP {resp.status} from GET /v1/sandboxes/<id>/tunnels/<port>"
            )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/sandboxes/<id>/tunnels/<port>")
        info = TunnelInfo.from_dict(parsed)
        if info.port != validated_port:
            raise ValueError(
                f"tunnel response port {info.port} does not match requested port {validated_port}"
            )
        return info

    def delete_tunnel(
        self,
        job_id: str,
        port: int,
        *,
        tunnel_id: str | None = None,
    ) -> DeleteTunnelResponse:
        """Delete a tunnel (`DELETE /v1/sandboxes/<id>/tunnels/<port>[?tunnel_id=<t>]`)."""
        jid = validate_job_id(job_id)
        validated_port = validate_tunnel_port(port)
        path = f"/v1/sandboxes/{jid}/tunnels/{validated_port}"
        if tunnel_id is not None:
            tid = validate_tunnel_id(tunnel_id)
            path = f"{path}?tunnel_id={tid}"
        resp = self._request("DELETE", path, idempotent=True, retry_on_fresh=True)
        if resp.status != 200:
            raise TransportError(
                f"unexpected HTTP {resp.status} from DELETE /v1/sandboxes/<id>/tunnels/<port>"
            )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from DELETE /v1/sandboxes/<id>/tunnels/<port>"
            )
        return DeleteTunnelResponse.from_dict(parsed)

    def rotate_tunnel(
        self,
        job_id: str,
        port: int,
    ) -> TunnelInfo:
        """Rotate a tunnel's token (`POST /v1/sandboxes/<id>/tunnels/<port>/rotate`)."""
        jid = validate_job_id(job_id)
        validated_port = validate_tunnel_port(port)
        path = f"/v1/sandboxes/{jid}/tunnels/{validated_port}/rotate"
        resp = self._request(
            "POST",
            path,
            json_body={},
            idempotent=False,
        )
        if resp.status != 200:
            raise TransportError(
                f"unexpected HTTP {resp.status} from POST /v1/sandboxes/<id>/tunnels/<port>/rotate"
            )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from POST /v1/sandboxes/<id>/tunnels/<port>/rotate"
            )
        info = TunnelInfo.from_dict(parsed)
        if info.port != validated_port:
            raise ValueError(
                f"tunnel rotate response port {info.port} does not match requested port {validated_port}"
            )
        return info

    def fs(self, job_id: str) -> SandboxFs:
        """Construct a direct sandbox filesystem handle (`SandboxFs`) for `job_id`."""
        return SandboxFs(self, job_id)

    def exec_start(
        self,
        job_id: str,
        command: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout_ms: int | None = None,
        stdin: str | None = None,
        detached: bool = False,
        stream: bool = False,
        max_output_buffer_bytes: int | None = None,
    ) -> ExecHandle:
        """Start a managed background or streaming exec (`POST /v1/sandboxes/{job_id}/exec/start`)."""
        jid = validate_job_id(job_id)
        payload = build_exec_start_payload(
            command,
            env=env,
            workdir=workdir,
            timeout_ms=timeout_ms,
            stdin=stdin,
            detached=detached,
            stream=stream,
            max_output_buffer_bytes=max_output_buffer_bytes,
        )
        path = f"/v1/sandboxes/{jid}/exec/start"
        resp = self._request(
            "POST",
            path,
            json_body=payload,
            idempotent=False,
            is_exec=True,
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from POST /exec/start")
        started = ExecStarted.from_dict(parsed)
        return ExecHandle(
            self,
            jid,
            started.exec_id,
            pid=started.pid,
            initial_state=started.state,
        )

    def exec_handle(self, job_id: str, exec_id: str) -> ExecHandle:
        """Attach an `ExecHandle` to an existing `exec_id` on `job_id`."""
        return ExecHandle(self, job_id, exec_id)

    # ------------------------------------------------------------------
    # JobGroup gang scheduling (`/v1/job-groups`, `#2901`)
    # ------------------------------------------------------------------

    def create_job_group(
        self,
        name: str,
        world_size: int,
        *,
        image: str,
        placement: str | GroupPlacementMode = GroupPlacementMode.GANG,
        locality: str | GroupLocality = GroupLocality.NONE,
        anti_affinity_host: bool = False,
        fate_sharing: str | GroupFateSharing = GroupFateSharing.INDEPENDENT,
        gpu: GpuConstraint | str | None = None,
        gpu_affinity: GpuAffinitySpec | Mapping[str, Any] | None = None,
        master_port: int | None = None,
        regions: Sequence[str] | None = None,
        region_fallback: bool | None = None,
        command: Sequence[str] | None = None,
        vcpus: float | None = None,
        ram_mib: int | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        runtime: str | JobRuntime | None = None,
        env: Mapping[str, str] | None = None,
        labels: Mapping[str, str] | None = None,
        wait: bool | None = None,
        wait_timeout_ms: int | None = None,
        idempotency_key: str | None = None,
    ) -> JobGroupInfo:
        """Create a `JobGroup` (`POST /v1/job-groups`)."""
        idem_key = idempotency_key if idempotency_key is not None else generate_request_id()
        payload = build_create_job_group_payload(
            name=name,
            world_size=world_size,
            image=image,
            placement=placement,
            locality=locality,
            anti_affinity_host=anti_affinity_host,
            fate_sharing=fate_sharing,
            gpu=gpu,
            gpu_affinity=gpu_affinity,
            master_port=master_port,
            regions=regions,
            region_fallback=region_fallback,
            command=command,
            vcpus=vcpus,
            ram_mib=ram_mib,
            tier=tier,
            runtime=runtime,
            env=env,
            labels=labels,
            wait=wait,
            wait_timeout_ms=wait_timeout_ms,
        )
        resp = self._request(
            "POST",
            "/v1/job-groups",
            json_body=payload,
            extra_headers={"Idempotency-Key": idem_key},
            idempotent=True,
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/job-groups")
        return JobGroupInfo.from_dict(parsed)

    def get_job_group(self, group_id: str) -> JobGroupInfo:
        """Inspect one `JobGroup` (`GET /v1/job-groups/<group_id>`)."""
        gid = validate_group_id(group_id)
        resp = self._request("GET", f"/v1/job-groups/{gid}", idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/job-groups/<group_id>")
        return JobGroupInfo.from_dict(parsed)

    def list_job_groups(
        self,
        *,
        limit: int | None = None,
        cursor: str | None = None,
    ) -> JobGroupListResponse:
        """List `JobGroup` records (`GET /v1/job-groups`)."""
        params: list[str] = []
        if limit is not None:
            params.append(f"limit={self._validate_u32(limit, 'limit', non_zero=True)}")
        if cursor is not None:
            params.append(f"cursor={validate_path_segment(cursor, 'cursor')}")
        path = "/v1/job-groups" if not params else f"/v1/job-groups?{'&'.join(params)}"
        resp = self._request("GET", path, idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/job-groups")
        return JobGroupListResponse.from_dict(parsed)

    def delete_job_group(self, group_id: str) -> DeleteJobGroupResponse:
        """Delete a `JobGroup` (`DELETE /v1/job-groups/<group_id>`)."""
        gid = validate_group_id(group_id)
        resp = self._request("DELETE", f"/v1/job-groups/{gid}", idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/job-groups/<group_id>")
        return DeleteJobGroupResponse.from_dict(parsed)

    # ------------------------------------------------------------------
    # Wave 2B: Secrets (/v1/secrets) & Billing (/v1/billing/*)
    # ------------------------------------------------------------------

    def put_secret(
        self,
        name: str,
        value: str,
        *,
        description: str | None = None,
        allowed_hosts: Sequence[str] | None = None,
    ) -> SecretMetadata:
        """Create or update a tenant secret (`PUT /v1/secrets/{name}`)."""
        valid_name = validate_secret_name(name)
        req = PutSecretRequest(
            value=value,
            description=description,
            allowed_hosts=tuple(allowed_hosts) if allowed_hosts is not None else None,
        )
        encoded = urllib.parse.quote(valid_name, safe="")
        resp = self._request(
            "PUT",
            f"/v1/secrets/{encoded}",
            json_body=req.to_dict(),
            idempotent=True,
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PUT /v1/secrets/{name}")
        return SecretMetadata.from_dict(parsed)

    def get_secret(self, name: str) -> SecretMetadata:
        """Fetch tenant secret metadata (`GET /v1/secrets/{name}`)."""
        valid_name = validate_secret_name(name)
        encoded = urllib.parse.quote(valid_name, safe="")
        resp = self._request("GET", f"/v1/secrets/{encoded}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/secrets/{name}")
        return SecretMetadata.from_dict(parsed)

    def list_secrets(
        self,
        *,
        cursor: str | None = None,
        limit: int | None = None,
    ) -> SecretListResponse:
        """List tenant secret metadata (`GET /v1/secrets`)."""
        params: list[tuple[str, str]] = []
        if cursor is not None:
            params.append(("cursor", str(cursor)))
        if limit is not None:
            params.append(("limit", str(self._validate_u32(limit, "limit", non_zero=True))))
        qs = urllib.parse.urlencode(params, quote_via=urllib.parse.quote)
        path = f"/v1/secrets?{qs}" if qs else "/v1/secrets"
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/secrets")
        return SecretListResponse.from_dict(parsed)

    def delete_secret(self, name: str) -> DeletedResponse:
        """Delete a tenant secret (`DELETE /v1/secrets/{name}`)."""
        valid_name = validate_secret_name(name)
        encoded = urllib.parse.quote(valid_name, safe="")
        resp = self._request("DELETE", f"/v1/secrets/{encoded}")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/secrets/{name}")
        return DeletedResponse.from_dict(parsed)

    def billing_usage(
        self,
        *,
        start_unix_ms: int | None = None,
        end_unix_ms: int | None = None,
    ) -> BillingUsageSummary:
        """Fetch tenant billing usage summary (`GET /v1/billing/usage`)."""
        validate_billing_time_range(start_unix_ms, end_unix_ms)
        params: list[tuple[str, str]] = []
        if start_unix_ms is not None:
            params.append(("start_unix_ms", str(start_unix_ms)))
        if end_unix_ms is not None:
            params.append(("end_unix_ms", str(end_unix_ms)))
        qs = urllib.parse.urlencode(params, quote_via=urllib.parse.quote)
        path = f"/v1/billing/usage?{qs}" if qs else "/v1/billing/usage"
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/billing/usage")
        return BillingUsageSummary.from_dict(parsed)

    def billing_ledger(
        self,
        *,
        cursor: str | None = None,
        limit: int | None = None,
        start_unix_ms: int | None = None,
        end_unix_ms: int | None = None,
    ) -> BillingLedgerResponse:
        """List tenant billing debit ledger entries (`GET /v1/billing/ledger`)."""
        validate_billing_time_range(start_unix_ms, end_unix_ms)
        params: list[tuple[str, str]] = []
        if cursor is not None:
            params.append(("cursor", str(cursor)))
        if limit is not None:
            params.append(("limit", str(self._validate_u32(limit, "limit", non_zero=True))))
        if start_unix_ms is not None:
            params.append(("start_unix_ms", str(start_unix_ms)))
        if end_unix_ms is not None:
            params.append(("end_unix_ms", str(end_unix_ms)))
        qs = urllib.parse.urlencode(params, quote_via=urllib.parse.quote)
        path = f"/v1/billing/ledger?{qs}" if qs else "/v1/billing/ledger"
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/billing/ledger")
        return BillingLedgerResponse.from_dict(parsed)

    @classmethod
    def _parse_sandbox_response(cls, resp: RawHttpResponse) -> SandboxInfo:
        parsed = cls._try_parse_json(resp)
        if isinstance(parsed, dict):
            return SandboxInfo.from_dict(parsed)
        return SandboxInfo.from_kv_text(cls._decode_text(resp))
