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
    NotFoundError,
    TimeoutError as RvisorTimeoutError,
    TransportError,
    UnsupportedOperationError,
)
from .rpc import ENV_RPC_URL, RpcTransport, is_rpc_url, resolve_rpc_url
from .transport import HttpTransport, RawHttpResponse
from .types import (
    AcmeChallenge,
    AliasBinding,
    AliasListResponse,
    ApiKeyMetadata,
    CertificateList,
    CertificateMetadata,
    CreateMode,
    CustomDomainRecord,
    DeleteAliasResponse,
    DeleteIngressRouteResponse,
    ExecResult,
    FrontendQuotasResponse,
    FrontendSandboxResponse,
    FrontendSandboxesResponse,
    FrontendWorkersResponse,
    HealthStatus,
    IngressLookupResponse,
    IngressRouteRecord,
    IssuedApiKey,
    IssuedServiceToken,
    JobRuntime,
    JobTier,
    PreemptionOutcome,
    RevokedServiceToken,
    SandboxInfo,
    ServiceAuthMode,
    ServiceTokenList,
    Snapshot,
    SnapshotMode,
    StoreCertificateRequest,
    TenantQuotaSnapshot,
    TenantRecord,
    TerminateOutcome,
    TerminateResponse,
    WorkerInfo,
    parse_kv_lines,
    validate_digest,
    validate_ingress_segment,
    validate_job_id,
    validate_path_segment,
    validate_request_id,
)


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


class Client:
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
        )
        if not (200 <= resp.status < 300):
            self._raise_api_error(resp)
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

    @classmethod
    def _raise_api_error(cls, resp: RawHttpResponse) -> None:
        raw_text = cls._decode_text(resp).strip()
        code: str | None = None
        message = raw_text or resp.reason
        if raw_text.startswith("{"):
            try:
                payload = json.loads(raw_text)
                if isinstance(payload, dict):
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
            except json.JSONDecodeError:
                pass
        elif "=" in raw_text:
            kv = parse_kv_lines(raw_text)
            code = kv.get("error")
            message = kv.get("message", raw_text)

        if resp.status == 404:
            raise NotFoundError(resp.status, message, code=code, body=raw_text)
        if resp.status == 501:
            raise UnsupportedOperationError(resp.status, message, code=code, body=raw_text)
        raise ApiError(resp.status, message, code=code, body=raw_text)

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
    ) -> SandboxInfo:
        """Create, clone, or resume a sandbox via `POST /v1/sandboxes` or `RVRP`."""
        req_id = validate_request_id(request_id) if request_id else generate_request_id()
        mode_enum = CreateMode.coerce(mode)
        runtime_enum: JobRuntime | None = None
        if runtime is not None:
            if not isinstance(runtime, (str, JobRuntime)):
                raise ValueError(f"invalid runtime {runtime!r} (expected 'rvisor' or 'bare')")
            runtime_enum = JobRuntime.coerce(runtime)
            if runtime_enum not in (JobRuntime.RVISOR, JobRuntime.BARE):
                raise ValueError(
                    f"unsupported sandbox runtime {runtime_enum.value!r} (expected 'rvisor' or 'bare')"
                )
        tier_enum = JobTier.coerce(tier)
        if preemption_outcome is None:
            po_enum = (
                PreemptionOutcome.TERMINATE
                if runtime_enum == JobRuntime.BARE
                else PreemptionOutcome.MOVE
            )
        else:
            po_enum = PreemptionOutcome.coerce(preemption_outcome)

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

        # RVRP CreateSandbox has no resume/clone mode, non-rvisor runtime, manifest digest, shape
        # class, deadline, batch tier, or inline spec (argv/env/tty).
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
            and tier_enum in (JobTier.ON_DEMAND, JobTier.SPOT)
        ):
            return self._rpc.create_sandbox(
                request_id=req_id,
                spec_digest=validate_digest(spec_digest, "spec_digest") if spec_digest else None,
                image_digest=validate_digest(image_digest, "image_digest") if image_digest else None,
                tier=tier_enum,
                preemption_outcome=po_enum,
                cpu_millis=cpu_millis,
                memory_mib=memory_mib,
                wait_ready=wait_ready,
                name=name,
            )

        # RVRP RestoreSandbox handles clone and resume when manifest_digest is set and no HTTP-only fields are present.
        if (
            self._rpc is not None
            and mode_enum in (CreateMode.CLONE, CreateMode.RESUME)
            and runtime_enum in (None, JobRuntime.RVISOR)
            and manifest_digest is not None
            and spec_digest is None
            and image_digest is None
            and image is None
            and not inline_spec
            and shape_class is None
            and deadline_unix_ms is None
            and tier_enum in (JobTier.ON_DEMAND, JobTier.SPOT)
            and (
                (mode_enum == CreateMode.CLONE and job_id is None)
                or (mode_enum == CreateMode.RESUME and job_id is not None)
            )
        ):
            validated_jid = validate_job_id(job_id) if job_id is not None else None
            if mode_enum == CreateMode.CLONE or (validated_jid is not None and validated_jid != "0:0"):
                return self._rpc.restore_sandbox(
                    request_id=req_id,
                    manifest_digest=validate_digest(manifest_digest, "manifest_digest"),
                    mode=mode_enum,
                    job_id=validated_jid,
                    tier=tier_enum,
                    preemption_outcome=po_enum,
                    cpu_millis=cpu_millis,
                    memory_mib=memory_mib,
                    wait_ready=wait_ready,
                    name=name,
                )

        payload: dict[str, Any] = {
            "request_id": req_id,
            "mode": mode_enum.value,
            "tier": tier_enum.value,
            "preemption_outcome": po_enum.value,
        }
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

        path = "/v1/sandboxes?wait=false" if wait_ready is False else "/v1/sandboxes"
        resp = self._request(
            "POST",
            path,
            json_body=payload,
            extra_headers={"Idempotency-Key": req_id},
            idempotent=True,
        )
        return self._parse_sandbox_response(resp)

    def get_sandbox(self, job_id: str) -> SandboxInfo:
        """Inspect a sandbox via `GET /v1/sandboxes/<shard>:<sequence>`."""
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
        """Run a command inside a sandbox via `POST /v1/sandboxes/<id>/exec` (M2+)."""
        jid = validate_job_id(job_id)
        if isinstance(cmd, (str, bytes)):
            raise TypeError("exec cmd must be a sequence of argv strings, not a bare string/bytes")
        cmd_list = [str(part) for part in cmd]
        if not cmd_list:
            raise ValueError("exec cmd must not be empty")
        if timeout_ms is not None and (isinstance(timeout_ms, bool) or int(timeout_ms) <= 0):
            raise ValueError(f"timeout_ms must be positive, got {timeout_ms!r}")
        payload: dict[str, Any] = {
            "cmd": cmd_list,
            "env": {str(k): str(v) for k, v in (env or {}).items()},
            "workdir": workdir,
            "timeout_ms": int(timeout_ms) if timeout_ms is not None else None,
            "snapshot": bool(snapshot),
        }
        req_timeout = (int(timeout_ms) / 1000.0 + 5.0) if timeout_ms is not None else None
        resp = self._request(
            "POST",
            f"/v1/sandboxes/{jid}/exec",
            json_body=payload,
            timeout=req_timeout,
            idempotent=False,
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

    def _with_optional_tenant_query(self, path: str, tenant_id: int | None) -> str:
        if tenant_id is None:
            return path
        tid = self._validate_u64(tenant_id, "tenant_id", non_zero=True)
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

    @classmethod
    def _parse_sandbox_response(cls, resp: RawHttpResponse) -> SandboxInfo:
        parsed = cls._try_parse_json(resp)
        if isinstance(parsed, dict):
            return SandboxInfo.from_dict(parsed)
        return SandboxInfo.from_kv_text(cls._decode_text(resp))
