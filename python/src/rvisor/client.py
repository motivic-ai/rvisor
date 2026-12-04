"""Low-level client for the rvisor control plane: `RVRP` v2 for the sandbox lifecycle when an
RPC URL is configured (`RVISOR_RPC_URL` or an `rvrp://` URL), HTTP/1.1 API v1 for the rest."""

from __future__ import annotations

import json
import os
import secrets
import time
from typing import Any, Mapping, Sequence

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
    TimeoutError as RvisorTimeoutError,
    TransportError,
    TunnelConflictError,
    TunnelGenerationConflictError,
    TunnelLimitError,
    TunnelNotTokenAuthError,
    UnsupportedOperationError,
)
from .rpc import ENV_RPC_URL, RpcTransport, is_rpc_url, resolve_rpc_url
from .transport import HttpTransport, RawHttpResponse
from .types import (
    AcmeChallenge,
    AliasBinding,
    AliasListResponse,
    ApiDeletedSnapshot,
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
    DEFAULT_EXEC_TIMEOUT_MS,
    DeleteTunnelResponse,
    ExecResult,
    FrontendQuotasResponse,
    FrontendSandboxResponse,
    FrontendSandboxesResponse,
    FrontendWorkersResponse,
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
    RetireFunctionRevisionResponse,
    RevokedServiceToken,
    SandboxInfo,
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
    validate_cron_trigger_name,
    validate_digest,
    validate_function_name,
    validate_ingress_segment,
    validate_job_id,
    validate_path_segment,
    validate_request_id,
    validate_snapshot_manifest_digest,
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

    def stream_exec(
        self,
        job_id: str,
        *,
        stdin: bytes = b"",
        chunk_count: int = 0,
        chunk_bytes: int = 0,
        delay_ms: int = 0,
    ) -> list[Any]:
        """Run one `RVRP` `StreamExec` request and return its `ExecStreamChunk`s."""
        return self._require_rpc().stream_exec(
            validate_job_id(job_id),
            stdin=stdin,
            chunk_count=chunk_count,
            chunk_bytes=chunk_bytes,
            delay_ms=delay_ms,
        )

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
    def _extract_conflict_next_revision(
        payload: Mapping[str, Any] | None,
        message: str,
    ) -> int | None:
        u64_max = 0xFFFF_FFFF_FFFF_FFFF
        if payload is not None:
            for key in ("next_revision", "actual_revision", "revision"):
                val = payload.get(key)
                if not isinstance(val, bool) and isinstance(val, int) and 1 <= val <= u64_max:
                    return val
        marker = "next revision is "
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
            next_rev = cls._extract_conflict_next_revision(payload_dict, message)
            raise RevisionConflictError(
                resp.status,
                message,
                code=code,
                body=raw_text,
                next_revision=next_rev,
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

    def version(self) -> VersionInfo:
        """Call `GET /v1/version` and return server binary version metadata."""
        resp = self._request("GET", VERSION_ENDPOINT_PATH)
        raw_hdr = resp.header(X_RVISOR_BINARY_VERSION_HEADER)
        header_tag = raw_hdr.strip() if raw_hdr and raw_hdr.strip() else None
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict):
            try:
                return VersionInfo.from_dict(parsed, header_tag=header_tag)
            except ValueError as exc:
                raise TransportError(f"invalid /v1/version JSON payload: {exc}") from exc
        text = self._decode_text(resp).strip()
        try:
            return VersionInfo.from_text(text, header_tag=header_tag)
        except ValueError as exc:
            raise TransportError(str(exc)) from exc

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
        request_id: str | None = None,
        mode: str | CreateMode = CreateMode.CREATE,
        runtime: str | JobRuntime | None = None,
        job_id: str | None = None,
        manifest_digest: str | None = None,
        spec_digest: str | None = None,
        image_digest: str | None = None,
        image: str | None = None,
        argv: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        tty: bool | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        within_ms: int | None = None,
        preemption_outcome: str | PreemptionOutcome | None = None,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        shape_class: int | None = None,
        deadline_unix_ms: int | None = None,
        wait_ready: bool | None = None,
        name: str | None = None,
        constraints: SchedulingConstraints | None = None,
        arch: str | GuestArch | None = None,
        os: str | GuestOs | None = None,
        cpu_caps: Sequence[str] | None = None,
        cpu_perf: float | None = None,
        cpu_class: str | None = None,
        gpu: GpuConstraint | None = None,
        region: str | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        disk_mib: int | None = None,
        sensitive: bool | None = None,
    ) -> SandboxInfo:
        """Create, clone, or resume a sandbox via `POST /v1/sandboxes` or `RVRP`.

        If a resume or clone over RVRP is accepted and the API then cannot read the sandbox, the
        returned info holds what the readiness wait observed (pending without a wait) and its
        `last_snapshot` is `None` even if one exists; `get_sandbox` gives the current value.
        """
        req_id = validate_request_id(request_id) if request_id else generate_request_id()
        mode_enum = CreateMode.coerce(mode)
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

        if mode_enum == CreateMode.CLONE and not manifest_digest:
            raise ValueError("manifest_digest is required when mode='clone'")
        if mode_enum == CreateMode.RESUME and not job_id:
            raise ValueError("job_id is required when mode='resume'")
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

        inline_spec = argv is not None or env is not None or tty is not None
        if inline_spec:
            if not image or not str(image).strip():
                raise ValueError("image is required when argv, env, or tty is set")
            if spec_digest is not None or manifest_digest is not None or mode_enum == CreateMode.RESUME:
                raise ValueError(
                    "argv/env/tty cannot be combined with spec_digest, manifest_digest, or mode='resume'"
                )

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
                vcpus,
                vcpus_limit,
                ram_mib,
                ram_mib_limit,
                disk_mib,
                sensitive,
            )
        )
        if constraints is not None and has_constraint_kwargs:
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
            if cpu_millis is not None or memory_mib is not None:
                raise ValueError(
                    "cannot specify legacy 'cpu_millis' or 'memory_mib' together with scheduling constraints"
                )
            constraint_payload = effective_constraints.to_payload_fields()

        # RVRP CreateSandbox has no resume/clone mode, non-rvisor runtime, manifest digest, shape
        # class, deadline, batch tier, inline spec (argv/env/tty), or #794 scheduling constraints.
        if (
            self._rpc is not None
            and mode_enum == CreateMode.CREATE
            and runtime_enum in (None, JobRuntime.RVISOR)
            and job_id is None
            and manifest_digest is None
            and shape_class is None
            and deadline_unix_ms is None
            and not inline_spec
            and within_ms is None
            and effective_constraints is None
            and tier_enum in (JobTier.ON_DEMAND, JobTier.SPOT)
        ):
            return self._rpc.create_sandbox(
                request_id=req_id,
                spec_digest=validate_digest(spec_digest, "spec_digest") if spec_digest else None,
                image_digest=validate_digest(image_digest, "image_digest") if image_digest else None,
                tier=tier_enum,
                preemption_outcome=po_enum or PreemptionOutcome.MOVE,
                cpu_millis=cpu_millis,
                memory_mib=memory_mib,
                wait_ready=wait_ready,
                name=name,
            )

        if (
            self._rpc is not None
            and mode_enum in (CreateMode.CLONE, CreateMode.RESUME)
            and runtime_enum in (None, JobRuntime.RVISOR)
            and spec_digest is None
            and image_digest is None
            and image is None
            and not inline_spec
            and shape_class is None
            and deadline_unix_ms is None
            and effective_constraints is None
            and tier_enum in (JobTier.ON_DEMAND, JobTier.SPOT)
            and (
                (mode_enum == CreateMode.CLONE and job_id is None)
                or (mode_enum == CreateMode.RESUME and job_id is not None)
            )
        ):
            validated_jid = validate_job_id(job_id) if job_id is not None else None
            if mode_enum == CreateMode.CLONE or (validated_jid is not None and validated_jid != format_job_id(0, 0)):
                return self._rpc.restore_sandbox(
                    request_id=req_id,
                    manifest_digest=(
                        validate_digest(manifest_digest, "manifest_digest") if manifest_digest is not None else None
                    ),
                    mode=mode_enum,
                    job_id=validated_jid,
                    tier=tier_enum,
                    preemption_outcome=po_enum or PreemptionOutcome.MOVE,
                    cpu_millis=cpu_millis,
                    memory_mib=memory_mib,
                    wait_ready=wait_ready,
                    name=name,
                )

        payload: dict[str, Any] = {
            "request_id": req_id,
            "mode": mode_enum.value,
            "tier": tier_enum.value,
        }
        if po_enum is not None:
            payload["preemption_outcome"] = po_enum.value
        if runtime_enum is not None:
            payload["runtime"] = runtime_enum.value
        if job_id is not None:
            payload["job_id"] = validate_job_id(job_id)
        if manifest_digest is not None:
            payload["manifest_digest"] = validate_digest(manifest_digest, "manifest_digest")
        if spec_digest is not None:
            payload["spec_digest"] = validate_digest(spec_digest, "spec_digest")
        if image_digest is not None:
            payload["image_digest"] = validate_digest(image_digest, "image_digest")
        if image is not None:
            payload["image"] = str(image)
        if argv is not None:
            if isinstance(argv, (str, bytes)):
                raise ValueError("argv must be a sequence of strings, not a bare string/bytes")
            payload["argv"] = [str(a) for a in argv]
        if env is not None:
            payload["env"] = {str(k): str(v) for k, v in env.items()}
        if tty is not None:
            payload["tty"] = bool(tty)
        if cpu_millis is not None:
            payload["cpu_millis"] = int(cpu_millis)
        if memory_mib is not None:
            payload["memory_mib"] = int(memory_mib)
        if shape_class is not None:
            payload["shape_class"] = int(shape_class)
        if deadline_unix_ms is not None:
            payload["deadline_unix_ms"] = int(deadline_unix_ms)
        if within_ms is not None:
            payload["within_ms"] = int(within_ms)
        if wait_ready is not None:
            payload["wait_ready"] = bool(wait_ready)
        if name is not None:
            payload["name"] = str(name)
        if constraint_payload is not None:
            payload.update(constraint_payload)

        path = "/v1/sandboxes?wait=false" if wait_ready is False else "/v1/sandboxes"
        resp = self._request(
            "POST",
            path,
            json_body=payload,
            extra_headers={"Idempotency-Key": req_id},
            idempotent=True,
        )
        return self._parse_sandbox_response(resp)

    def resume_sandbox(
        self,
        job_id: str,
        *,
        manifest_digest: str | None = None,
        request_id: str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome | None = None,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        name: str | None = None,
        wait_ready: bool | None = None,
    ) -> SandboxInfo:
        """Resume a stopped sandbox keeping its `job_id` (`mode="resume"`).

        When `manifest_digest` is omitted (`None`), the control plane defaults to the
        sandbox's recorded `last_snapshot` (Issue #402).
        """
        return self.create_sandbox(
            request_id=request_id,
            mode=CreateMode.RESUME,
            job_id=job_id,
            manifest_digest=manifest_digest,
            tier=tier,
            preemption_outcome=preemption_outcome,
            cpu_millis=cpu_millis,
            memory_mib=memory_mib,
            name=name,
            wait_ready=wait_ready,
        )

    def get_sandbox(self, job_id: str) -> SandboxInfo:
        """Inspect a sandbox via `GET /v1/sandboxes/<job_id>`."""
        jid = validate_job_id(job_id)
        if self._rpc is not None:
            return self._rpc.get_sandbox(jid)
        resp = self._request("GET", f"/v1/sandboxes/{jid}")
        return self._parse_sandbox_response(resp)

    def list_sandboxes(self) -> list[SandboxInfo]:
        """List sandboxes via `GET /v1/sandboxes`."""
        if self._rpc is not None:
            return self._rpc.list_sandboxes()
        resp = self._request("GET", "/v1/sandboxes")
        parsed = self._try_parse_json(resp)
        if parsed is None:
            return []
        if isinstance(parsed, list):
            items = parsed
        elif isinstance(parsed, dict) and isinstance(parsed.get("sandboxes"), list):
            items = parsed["sandboxes"]
        else:
            raise TransportError("unexpected JSON structure from GET /v1/sandboxes")
        return [SandboxInfo.from_dict(item) for item in items]

    def list_workers(self) -> list[WorkerInfo]:
        """List workers via `GET /v1/workers`."""
        resp = self._request("GET", "/v1/workers")
        parsed = self._try_parse_json(resp)
        if parsed is None:
            return []
        if isinstance(parsed, list):
            items = parsed
        elif isinstance(parsed, dict) and isinstance(parsed.get("workers"), list):
            items = parsed["workers"]
        else:
            raise TransportError("unexpected JSON structure from GET /v1/workers")
        return [WorkerInfo.from_dict(item) for item in items]

    def terminate_sandbox(
        self,
        job_id: str,
        *,
        grace_ms: int | None = None,
    ) -> TerminateResponse:
        """Terminate a sandbox via `POST /v1/sandboxes/<id>/terminate`."""
        jid = validate_job_id(job_id)
        if self._rpc is not None:
            grace = DEFAULT_TERMINATE_GRACE_MS if grace_ms is None else int(grace_ms)
            return self._rpc.terminate_sandbox(jid, max(0, grace))
        body: dict[str, Any] | None = None
        if grace_ms is not None:
            body = {"grace_ms": int(grace_ms)}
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

    def sandbox_output(self, job_id: str, *, offset: int = 0) -> SandboxOutput:
        """`GET /v1/sandboxes/<id>/output`: what the sandbox wrote from `offset`, while it
        runs and after it exits, for as long as the worker remembers it."""
        jid = validate_job_id(job_id)
        off = self._validate_u64(offset, "offset")
        resp = self._request(
            "GET",
            f"/v1/sandboxes/{jid}/output?offset={off}",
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
            "cmd": cmd_list,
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
        manifest_digest: str,
        *,
        tenant_id: int | None = None,
    ) -> ApiDeletedSnapshot:
        """Delete a snapshot manifest ownership record (`DELETE /v1/snapshots/<manifest_hex64>`).

        Validates `manifest_digest` client-side (non-empty 64-hex, non-zero, no path
        traversal) before sending any HTTP request. Optional `tenant_id` is passed as
        `?tenant_id=<u64>` for admin / unauthenticated callers (Issue #402).
        """
        hex64 = validate_snapshot_manifest_digest(manifest_digest, "manifest_digest")
        path = f"/v1/snapshots/{hex64}"
        if tenant_id is not None:
            tid = self._validate_u64(tenant_id, "tenant_id", non_zero=False)
            path = f"{path}?tenant_id={tid}"
        resp = self._request("DELETE", path, idempotent=True)
        parsed = self._try_parse_json(resp)
        if isinstance(parsed, dict):
            return ApiDeletedSnapshot.from_dict(parsed)
        text = self._decode_text(resp)
        if text.strip():
            return ApiDeletedSnapshot.from_text(text)
        raise TransportError("expected JSON object from DELETE /v1/snapshots/<manifest_digest>")

    def fork_sandbox(
        self,
        job_id: str,
        *,
        request_id: str | None = None,
        tier: str | JobTier | None = None,
        preemption_outcome: str | PreemptionOutcome | None = None,
        wait_ready: bool | None = None,
    ) -> SandboxInfo:
        """Fork a sandbox via `POST /v1/sandboxes/<id>/fork` (M3+)."""
        jid = validate_job_id(job_id)
        req_id = validate_request_id(request_id) if request_id else generate_request_id()
        payload: dict[str, Any] = {"request_id": req_id}
        if tier is not None:
            payload["tier"] = JobTier.coerce(tier).value
        if preemption_outcome is not None:
            payload["preemption_outcome"] = PreemptionOutcome.coerce(preemption_outcome).value
        if wait_ready is not None:
            payload["wait_ready"] = bool(wait_ready)
        resp = self._request(
            "POST",
            f"/v1/sandboxes/{jid}/fork",
            json_body=payload,
            extra_headers={"Idempotency-Key": req_id},
            idempotent=True,
        )
        return self._parse_sandbox_response(resp)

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
            if (
                not isinstance(tenant_id, int)
                or isinstance(tenant_id, bool)
                or tenant_id < 0
                or tenant_id > 0xFFFF_FFFF_FFFF_FFFF
            ):
                raise ValueError(
                    f"tenant_id must be a u64 integer (0..2^64-1), got {tenant_id!r}"
                )
            path = f"/v1/frontend/quotas?tenant_id={tenant_id}"
        else:
            path = "/v1/frontend/quotas"
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/frontend/quotas")
        return FrontendQuotasResponse.from_dict(parsed)

    # ------------------------------------------------------------------
    # M5 Control-Plane Surface: Aliases, Tenants/Keys/Quotas, & Ingress
    # ------------------------------------------------------------------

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

    # ------------------------------------------------------------------
    # M6 Service Bearer Tokens
    # ------------------------------------------------------------------

    def _with_optional_tenant_query(
        self, path: str, tenant_id: int | None, *, allow_zero: bool = False
    ) -> str:
        if tenant_id is None:
            return path
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=not allow_zero)
        return f"{path}?tenant_id={tid}"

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
    # M6 Ingress TLS Certificates & ACME HTTP-01 Challenges
    # ------------------------------------------------------------------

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
        """List stored ingress TLS certificate metadata (`GET /v1/ingress/certs`).

        Pass ``tenant_id=0`` (`PLATFORM_WILDCARD_TENANT_ID`) as an admin to list
        platform wildcard certificates.
        """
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
        """Fetch metadata for one stored ingress TLS certificate (`GET /v1/ingress/certs/<id>`).

        Pass ``tenant_id=0`` (`PLATFORM_WILDCARD_TENANT_ID`) as an admin to fetch
        a platform wildcard certificate.
        """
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
    # Function Pools (`/v1/functions*`, `/v1/internal/functions`)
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
        queue_object_id: int,
        *,
        image: str | None = None,
        spec_digest: str | None = None,
        argv: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        tenant_id: int | None = None,
        shape_class: int | None = None,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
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
    ) -> FunctionPool:
        """Create a tenant-scoped function pool (`POST /v1/functions`).

        With `argv` (and optionally `env`, a mapping of names to values) the API composes the
        replica's cold-boot spec from `image` and records its digest; `spec_digest` names a
        stored spec.
        """
        validated_name = validate_function_name(name)
        qid = self._validate_u64(queue_object_id, "queue_object_id", non_zero=True)
        if image is None and spec_digest is None:
            raise ValueError("at least one of `image` or `spec_digest` is required")

        payload: dict[str, Any] = {
            "name": validated_name,
            "queue_object_id": qid,
            **self._inline_function_spec(image, spec_digest, argv, env),
        }
        if image is not None:
            payload["image"] = self._validate_non_empty_no_ctrl(image, "image")
        if spec_digest is not None:
            payload["spec_digest"] = self._validate_non_empty_no_ctrl(spec_digest, "spec_digest")
        if tenant_id is not None:
            payload["tenant_id"] = self._validate_u64(tenant_id, "tenant_id")
        if shape_class is not None:
            payload["shape_class"] = self._validate_u32(shape_class, "shape_class")
        if cpu_millis is not None:
            payload["cpu_millis"] = self._validate_u32(cpu_millis, "cpu_millis", non_zero=True)
        if memory_mib is not None:
            payload["memory_mib"] = self._validate_u32(memory_mib, "memory_mib", non_zero=True)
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

        resp = self._request("POST", "/v1/functions", json_body=payload, idempotent=False)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/functions")
        return self._require_public_function_pool(FunctionPool.from_dict(parsed))

    @staticmethod
    def _inline_function_spec(image: Any, spec_digest: Any, argv: Any, env: Any) -> dict[str, Any]:
        """`argv` and `env` of a function create or update, checked as the API checks them."""
        if argv is None and env is None:
            return {}
        if not isinstance(image, str) or isinstance(spec_digest, str):
            raise ValueError("`argv` and `env` go with `image` and without `spec_digest`")
        if argv is None or isinstance(argv, (str, bytes)) or not argv or not all(isinstance(a, str) for a in argv):
            raise ValueError("`argv` must be the command the replica runs, as a sequence of strings")
        out: dict[str, Any] = {"argv": list(argv)}
        if env is not None:
            if not isinstance(env, Mapping) or not all(isinstance(k, str) and isinstance(v, str) for k, v in env.items()):
                raise ValueError("`env` must map names to string values")
            out["env"] = dict(env)
        return out

    @staticmethod
    def _require_public_function_pool(pool: FunctionPool) -> FunctionPool:
        if pool.next_revision is None or pool.revisions is None:
            raise ValueError("public function pool response missing 'next_revision' or 'revisions'")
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

    def list_internal_functions(self) -> FunctionPoolList:
        """Admin-only discovery listing all function pools (`GET /v1/internal/functions`)."""
        resp = self._request("GET", "/v1/internal/functions")
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/internal/functions")
        out = FunctionPoolList.from_dict(parsed)
        for fn in out.functions:
            self._require_internal_function_pool(fn)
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

    def get_function_status(self, name: str, *, tenant_id: int | None = None) -> FunctionStatus:
        """Fetch per-revision replica counts and last queue sample (`GET /v1/functions/<name>/status`)."""
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(
            f"/v1/functions/{seg}/status", tenant_id, allow_zero=True
        )
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/functions/<name>/status")
        return FunctionStatus.from_dict(parsed)

    def update_function(
        self,
        name: str,
        *,
        image: str | None = _UNSET,
        spec_digest: str | None = _UNSET,
        argv: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        queue_object_id: int | None = None,
        expected_revision: int | None = None,
        shape_class: int | None = None,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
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
        tenant_id: int | None = None,
    ) -> FunctionPool:
        """Atomically patch a function pool (`PATCH /v1/functions/<name>[?tenant_id=...]`).

        Pass ``image=None``, ``spec_digest=None``, or ``queue_age_target_ms=None`` to explicitly
        clear those optional fields with JSON ``null``. Raises ``RevisionConflictError`` on HTTP 409
        when ``expected_revision`` does not match the server's next revision.
        """
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(f"/v1/functions/{seg}", tenant_id, allow_zero=True)

        payload: dict[str, Any] = self._inline_function_spec(
            None if image is _UNSET else image, None if spec_digest is _UNSET else spec_digest, argv, env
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
        if queue_object_id is not None:
            payload["queue_object_id"] = self._validate_u64(
                queue_object_id, "queue_object_id", non_zero=True
            )
        if expected_revision is not None:
            payload["expected_revision"] = self._validate_u64(
                expected_revision, "expected_revision"
            )
        if shape_class is not None:
            payload["shape_class"] = self._validate_u32(shape_class, "shape_class")
        if cpu_millis is not None:
            payload["cpu_millis"] = self._validate_u32(cpu_millis, "cpu_millis", non_zero=True)
        if memory_mib is not None:
            payload["memory_mib"] = self._validate_u32(memory_mib, "memory_mib", non_zero=True)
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
    # Cron Triggers (`/v1/triggers/cron*`, `/v1/internal/triggers/cron`)
    # ------------------------------------------------------------------

    def create_cron_trigger(
        self,
        name: str,
        expr: str,
        *,
        target_function: str | None = None,
        target_image: str | None = None,
        spec_digest: str | None = None,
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

    def list_internal_cron_triggers(self, *, tenant_id: int | None = None) -> CronTriggerList:
        """Admin-only discovery listing cron triggers (`GET /v1/internal/triggers/cron[?tenant_id=...]`)."""
        path = self._with_optional_tenant_query("/v1/internal/triggers/cron", tenant_id)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/internal/triggers/cron")
        return CronTriggerList.from_dict(parsed)

    def get_cron_trigger(self, name: str, *, tenant_id: int | None = None) -> CronTrigger:
        """Fetch one cron trigger (`GET /v1/triggers/cron/<name>[?tenant_id=...]`)."""
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(f"/v1/triggers/cron/{seg}", tenant_id)
        resp = self._request("GET", path)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/triggers/cron/<name>")
        return CronTrigger.from_dict(parsed)

    def update_cron_trigger(
        self,
        name: str,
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
        """Atomically patch a cron trigger (`PATCH /v1/triggers/cron/<name>[?tenant_id=...]`).

        Pass ``target_function=None``, ``target_image=None``, or ``spec_digest=None`` to explicitly
        clear those optional fields with JSON ``null``.
        """
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(f"/v1/triggers/cron/{seg}", tenant_id)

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
            raise TransportError("expected JSON object from PATCH /v1/triggers/cron/<name>")
        return CronTrigger.from_dict(parsed)

    def delete_cron_trigger(
        self,
        name: str,
        *,
        tenant_id: int | None = None,
    ) -> DeleteCronTriggerResponse:
        """Delete a cron trigger (`DELETE /v1/triggers/cron/<name>[?tenant_id=...]`)."""
        seg = validate_path_segment(name, "name")
        path = self._with_optional_tenant_query(f"/v1/triggers/cron/{seg}", tenant_id)
        resp = self._request("DELETE", path, idempotent=True)
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/triggers/cron/<name>")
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
        tunnel_id: str,
        from_generation: int,
    ) -> TunnelInfo:
        """Rotate a tunnel's token (`POST /v1/sandboxes/<id>/tunnels/<port>/rotate`)."""
        jid = validate_job_id(job_id)
        validated_port = validate_tunnel_port(port)
        tid = validate_tunnel_id(tunnel_id)
        gen = self._validate_u64(from_generation, "from_generation", non_zero=True)
        if gen >= 0xFFFF_FFFF_FFFF_FFFF:
            raise ValueError("from_generation must be < 2^64 - 1")
        path = f"/v1/sandboxes/{jid}/tunnels/{validated_port}/rotate"
        resp = self._request(
            "POST",
            path,
            json_body={"tunnel_id": tid, "from_generation": gen},
            idempotent=True,
            retry_on_fresh=True,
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
        if info.tunnel_id != tid:
            raise ValueError(
                f"tunnel rotate response tunnel_id {info.tunnel_id!r} does not match requested {tid!r}"
            )
        if info.generation != gen + 1:
            raise ValueError(
                f"tunnel rotate response generation {info.generation} expected {gen + 1}"
            )
        return info

    @classmethod
    def _parse_sandbox_response(cls, resp: RawHttpResponse) -> SandboxInfo:
        parsed = cls._try_parse_json(resp)
        if isinstance(parsed, dict):
            return SandboxInfo.from_dict(parsed)
        return SandboxInfo.from_kv_text(cls._decode_text(resp))
