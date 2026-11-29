"""Low-level HTTP API v1 client for the rvisor control plane."""

from __future__ import annotations

import json
import os
import secrets
import time
from typing import Any, Mapping, Sequence

from .errors import (
    ApiError,
    ConfigurationError,
    NotFoundError,
    TimeoutError as RvisorTimeoutError,
    TransportError,
    UnsupportedOperationError,
)
from .transport import HttpTransport, RawHttpResponse
from .types import (
    CreateMode,
    ExecResult,
    FrontendQuotasResponse,
    FrontendSandboxResponse,
    FrontendSandboxesResponse,
    FrontendWorkersResponse,
    HealthStatus,
    JobTier,
    PreemptionOutcome,
    SandboxInfo,
    Snapshot,
    SnapshotMode,
    TerminateOutcome,
    TerminateResponse,
    WorkerInfo,
    parse_kv_lines,
    validate_digest,
    validate_job_id,
    validate_request_id,
)


ENV_API_URL_KEYS = (
    "RVISOR_API_URL",
    "RVISOR_GATEWAY_URL",
    "RVISOR_PLATFORM_GATEWAY_URL",
)
ENV_API_KEY = "RVISOR_API_KEY"


def resolve_api_url(url: str | None = None, env: Mapping[str, str] | None = None) -> str:
    """Resolve the API URL from an explicit argument or canonical environment variables."""
    if url is not None and url.strip():
        return url.strip()
    source = os.environ if env is None else env
    for key in ENV_API_URL_KEYS:
        val = source.get(key, "").strip()
        if val:
            return val
    raise ConfigurationError(
        "rvisor API URL is not configured; set RVISOR_API_URL (or pass url=...)"
    )


def resolve_api_key(api_key: str | None = None, env: Mapping[str, str] | None = None) -> str | None:
    """Resolve an optional Bearer API key."""
    if api_key is not None:
        trimmed = api_key.strip()
        return trimmed or None
    source = os.environ if env is None else env
    val = source.get(ENV_API_KEY, "").strip()
    return val or None


def generate_request_id() -> str:
    """Generate a random 32-hex-character (16-byte) idempotency request ID."""
    return secrets.token_hex(16)


class Client:
    """HTTP API v1 client implementing the Issue #4 control-plane contract."""

    def __init__(
        self,
        url: str | None = None,
        *,
        api_key: str | None = None,
        timeout: float = 30.0,
        pool_size: int = 16,
        keep_alive: bool = True,
    ) -> None:
        resolved_url = resolve_api_url(url)
        resolved_key = resolve_api_key(api_key)
        if resolved_key is not None and any(ch in resolved_key for ch in ("\r", "\n", "\x00")):
            raise ConfigurationError("API key contains illegal control characters")

        self._api_key = resolved_key
        self._transport = HttpTransport(
            resolved_url,
            timeout=timeout,
            pool_size=pool_size,
            keep_alive=keep_alive,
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
        return self._transport.base_url

    def close(self) -> None:
        self._transport.close()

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
        """Call `GET /healthz`."""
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
        job_id: str | None = None,
        manifest_digest: str | None = None,
        spec_digest: str | None = None,
        image_digest: str | None = None,
        image: str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome = PreemptionOutcome.MOVE,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        shape_class: int | None = None,
        deadline_unix_ms: int | None = None,
        wait_ready: bool | None = None,
    ) -> SandboxInfo:
        """Create or resume a sandbox via `POST /v1/sandboxes`."""
        req_id = validate_request_id(request_id) if request_id else generate_request_id()
        mode_enum = CreateMode.coerce(mode)
        tier_enum = JobTier.coerce(tier)
        po_enum = PreemptionOutcome.coerce(preemption_outcome)

        if mode_enum == CreateMode.RESUME and not job_id:
            raise ValueError("job_id is required when mode='resume'")

        payload: dict[str, Any] = {
            "request_id": req_id,
            "mode": mode_enum.value,
            "tier": tier_enum.value,
            "preemption_outcome": po_enum.value,
        }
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
        if cpu_millis is not None:
            payload["cpu_millis"] = int(cpu_millis)
        if memory_mib is not None:
            payload["memory_mib"] = int(memory_mib)
        if shape_class is not None:
            payload["shape_class"] = int(shape_class)
        if deadline_unix_ms is not None:
            payload["deadline_unix_ms"] = int(deadline_unix_ms)
        if wait_ready is not None:
            payload["wait_ready"] = bool(wait_ready)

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
        resp = self._request("GET", f"/v1/sandboxes/{jid}")
        return self._parse_sandbox_response(resp)

    def list_sandboxes(self) -> list[SandboxInfo]:
        """List sandboxes via `GET /v1/sandboxes`."""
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

    def wait_for_exit(
        self,
        job_id: str,
        *,
        timeout: float | None = 30.0,
        poll_interval: float = 0.05,
    ) -> SandboxInfo:
        """Poll `GET /v1/sandboxes/<id>` until the sandbox reports an exit."""
        jid = validate_job_id(job_id)
        if timeout is not None and timeout < 0:
            raise ValueError(f"timeout must be non-negative, got {timeout!r}")
        deadline = None if timeout is None else (time.monotonic() + float(timeout))
        sleep_s = max(0.005, float(poll_interval))
        while True:
            info = self.get_sandbox(jid)
            if info.is_exited:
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
        """Snapshot a sandbox via `POST /v1/sandboxes/<id>/snapshot` (M2+/M3+)."""
        jid = validate_job_id(job_id)
        mode_enum = SnapshotMode.coerce(mode)
        resp = self._request(
            "POST",
            f"/v1/sandboxes/{jid}/snapshot",
            json_body={"mode": mode_enum.value},
            idempotent=False,
        )
        parsed = self._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/sandboxes/<id>/snapshot")
        return Snapshot.from_dict(parsed, source_job_id=jid, mode=mode_enum)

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

    @classmethod
    def _parse_sandbox_response(cls, resp: RawHttpResponse) -> SandboxInfo:
        parsed = cls._try_parse_json(resp)
        if isinstance(parsed, dict):
            return SandboxInfo.from_dict(parsed)
        return SandboxInfo.from_kv_text(cls._decode_text(resp))
