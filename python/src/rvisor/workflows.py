"""Control-plane `/v1/workflows` CRUD, durable step-state runs, and `/v1/internal/workflows`
admin discovery types, validators, and client mixin (stdlib-only)."""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
from typing import Any, Mapping, Sequence

from .errors import TransportError
from .types import JobRuntime, JobTier, validate_job_id

# ============================================================================
# Constants (matching crates/rvisor-infra-api/src/workflows.rs)
# ============================================================================

MAX_WORKFLOW_NAME_LEN = 63
MAX_STEP_KEY_LEN = 128
MAX_IDEMPOTENCY_KEY_LEN = 128
MAX_ENTRY_FUNCTION_LEN = 128
MAX_RUN_ID_LEN = 128
MAX_DESCRIPTION_LEN = 1024
MAX_STEP_ERROR_LEN = 1024
MAX_STEPS_PER_RUN = 256
DEFAULT_WORKFLOW_MAX_RETRIES = 3
MAX_WORKFLOW_RETRIES = 100
DEFAULT_WORKFLOW_TIMEOUT_MS = 300_000
MAX_WORKFLOW_TIMEOUT_MS = 86_400_000
OUTPUT_DIGEST_HEX_LEN = 64

_UNSET: Any = object()
WORKFLOW_UNSET: Any = _UNSET

_U32_MAX = (1 << 32) - 1
_U64_MAX = (1 << 64) - 1
_HEX_CHARS = frozenset("0123456789abcdefABCDEF")
_KEY_EXTRA_CHARS = frozenset("._:-")


# ============================================================================
# Client-side Validators
# ============================================================================


def _validate_non_zero_tenant_id(tenant_id: int | None) -> int | None:
    if tenant_id is None:
        return None
    if isinstance(tenant_id, bool) or not isinstance(tenant_id, int):
        raise ValueError("tenant_id must be an integer")
    if tenant_id <= 0 or tenant_id > _U64_MAX:
        raise ValueError("tenant_id must be a non-zero unsigned 64-bit integer")
    return tenant_id


def validate_workflow_name(raw: str) -> str:
    if not isinstance(raw, str):
        raise ValueError("workflow `name` must be a string")
    raw_bytes = raw.encode("utf-8")
    if not raw_bytes or len(raw_bytes) > MAX_WORKFLOW_NAME_LEN:
        raise ValueError(
            f"workflow `name` must be 1..={MAX_WORKFLOW_NAME_LEN} bytes, got {len(raw_bytes)}"
        )
    if raw.startswith("-") or raw.endswith("-"):
        raise ValueError("workflow `name` must not start or end with `-`")
    if not all(("a" <= ch <= "z") or ("0" <= ch <= "9") or ch == "-" for ch in raw):
        raise ValueError("workflow `name` must contain only `[a-z0-9-]`")
    return raw


def _is_key_char(ch: str) -> bool:
    return (
        ("a" <= ch <= "z")
        or ("A" <= ch <= "Z")
        or ("0" <= ch <= "9")
        or ch in _KEY_EXTRA_CHARS
    )


def validate_step_key(raw: str) -> str:
    if not isinstance(raw, str):
        raise ValueError("`step_key` must be a string")
    raw_bytes = raw.encode("utf-8")
    if not raw_bytes or len(raw_bytes) > MAX_STEP_KEY_LEN:
        raise ValueError(
            f"`step_key` must be 1..={MAX_STEP_KEY_LEN} bytes, got {len(raw_bytes)}"
        )
    if raw in (".", ".."):
        raise ValueError("`step_key` must not be `.` or `..`")
    if not all(_is_key_char(ch) for ch in raw):
        raise ValueError("`step_key` must contain only `[a-zA-Z0-9._:-]`")
    return raw


def validate_run_id(raw: str) -> str:
    if not isinstance(raw, str):
        raise ValueError("`run_id` must be a string")
    raw_bytes = raw.encode("utf-8")
    if not raw_bytes or len(raw_bytes) > MAX_RUN_ID_LEN:
        raise ValueError(f"`run_id` must be 1..={MAX_RUN_ID_LEN} bytes, got {len(raw_bytes)}")
    if raw in (".", ".."):
        raise ValueError("`run_id` must not be `.` or `..`")
    if not all(_is_key_char(ch) for ch in raw):
        raise ValueError("`run_id` must contain only `[a-zA-Z0-9._:-]`")
    return raw


def validate_idempotency_key(raw: str) -> str:
    if not isinstance(raw, str):
        raise ValueError("`idempotency_key` must be a string")
    raw_bytes = raw.encode("utf-8")
    if not raw_bytes or len(raw_bytes) > MAX_IDEMPOTENCY_KEY_LEN:
        raise ValueError(
            f"`idempotency_key` must be 1..={MAX_IDEMPOTENCY_KEY_LEN} bytes, got {len(raw_bytes)}"
        )
    if not all(0x21 <= b <= 0x7E for b in raw_bytes):
        raise ValueError("`idempotency_key` must contain only printable non-whitespace ASCII")
    return raw


def validate_entry_function(raw: str) -> str:
    if not isinstance(raw, str):
        raise ValueError("`entry_function` must be a string")
    raw_bytes = raw.encode("utf-8")
    if not raw_bytes or len(raw_bytes) > MAX_ENTRY_FUNCTION_LEN:
        raise ValueError(
            f"`entry_function` must be 1..={MAX_ENTRY_FUNCTION_LEN} bytes, got {len(raw_bytes)}"
        )
    if not all(_is_key_char(ch) for ch in raw):
        raise ValueError("`entry_function` must contain only `[a-zA-Z0-9._:-]`")
    return raw


def validate_description(raw: str) -> str:
    if not isinstance(raw, str):
        raise ValueError("`description` must be a string")
    raw_bytes = raw.encode("utf-8")
    if len(raw_bytes) > MAX_DESCRIPTION_LEN:
        raise ValueError(
            f"`description` exceeds {MAX_DESCRIPTION_LEN} bytes (got {len(raw_bytes)})"
        )
    return raw


def validate_step_error(raw: str) -> str:
    if not isinstance(raw, str):
        raise ValueError("`error` must be a string")
    raw_bytes = raw.encode("utf-8")
    if len(raw_bytes) > MAX_STEP_ERROR_LEN:
        raise ValueError(f"`error` exceeds {MAX_STEP_ERROR_LEN} bytes (got {len(raw_bytes)})")
    return raw


def validate_steps_spec(steps: Sequence[str]) -> list[str]:
    if isinstance(steps, (str, bytes)):
        raise ValueError("`steps` must be a sequence of step key strings")
    items = list(steps)
    if len(items) > MAX_STEPS_PER_RUN:
        raise ValueError(
            f"`steps` exceeds maximum of {MAX_STEPS_PER_RUN} entries (got {len(items)})"
        )
    return [validate_step_key(s) for s in items]


def validate_output_digest(raw: str) -> str:
    if not isinstance(raw, str):
        raise ValueError("`output_digest` must be a 64-character hex string")
    if len(raw) != OUTPUT_DIGEST_HEX_LEN or not all(ch in _HEX_CHARS for ch in raw):
        raise ValueError(f"`output_digest` must be {OUTPUT_DIGEST_HEX_LEN} hex characters")
    return raw


def validate_workflow_retries(max_retries: int) -> int:
    if isinstance(max_retries, bool) or not isinstance(max_retries, int):
        raise ValueError("`max_retries` must be an integer")
    if max_retries < 0 or max_retries > MAX_WORKFLOW_RETRIES:
        raise ValueError(
            f"`max_retries` must be in 0..={MAX_WORKFLOW_RETRIES}, got {max_retries}"
        )
    return max_retries


def validate_workflow_timeout_ms(timeout_ms: int) -> int:
    if isinstance(timeout_ms, bool) or not isinstance(timeout_ms, int):
        raise ValueError("`timeout_ms` must be an integer")
    if timeout_ms <= 0 or timeout_ms > MAX_WORKFLOW_TIMEOUT_MS:
        raise ValueError(
            f"`timeout_ms` must be in 1..={MAX_WORKFLOW_TIMEOUT_MS}, got {timeout_ms}"
        )
    return timeout_ms


# ============================================================================
# Enums & Dataclasses
# ============================================================================


class WorkflowRunRecordStatus(str, Enum):
    """Lifecycle state of a control-plane `/v1/workflows` run."""

    RUNNING = "running"
    SUCCEEDED = "succeeded"
    FAILED = "failed"
    CANCELLED = "cancelled"

    @property
    def is_terminal(self) -> bool:
        return self is not WorkflowRunRecordStatus.RUNNING

    @classmethod
    def coerce(cls, value: WorkflowRunRecordStatus | str) -> WorkflowRunRecordStatus:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid workflow run status {value!r}")
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid workflow run status {value!r}: expected `running`, `succeeded`, `failed` or `cancelled`"
        )


class WorkflowStepStatus(str, Enum):
    """Checkpoint status of an individual step within a workflow run."""

    PENDING = "pending"
    RUNNING = "running"
    SUCCEEDED = "succeeded"
    FAILED = "failed"

    @classmethod
    def coerce(cls, value: WorkflowStepStatus | str) -> WorkflowStepStatus:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid step status {value!r}")
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid step status {value!r}: expected `pending`, `running`, `succeeded` or `failed`"
        )


def _coerce_tier(tier: JobTier | str) -> str:
    if isinstance(tier, JobTier):
        return tier.value
    if not isinstance(tier, str):
        raise ValueError(f"invalid tier {tier!r}")
    normalized = tier.strip().lower()
    if normalized in ("on-demand", "spot", "batch"):
        return normalized
    raise ValueError(f"invalid `tier` {tier!r}: expected `on-demand`, `spot` or `batch`")


def _coerce_runtime(runtime: JobRuntime | str) -> str:
    if isinstance(runtime, JobRuntime):
        if runtime not in (JobRuntime.RVISOR, JobRuntime.BARE):
            raise ValueError(
                f"unsupported workflow runtime {runtime.value!r} (expected `rvisor` or `bare`)"
            )
        return runtime.value
    if not isinstance(runtime, str):
        raise ValueError(f"invalid runtime {runtime!r}")
    normalized = runtime.strip().lower()
    if normalized in ("rvisor", "bare"):
        return normalized
    raise ValueError(f"invalid `runtime` {runtime!r}: expected `rvisor` or `bare`")


@dataclass(frozen=True)
class WorkflowDefinition:
    """Stored workflow definition returned by `/v1/workflows` endpoints."""

    tenant_id: int
    name: str
    generation: int
    steps: tuple[str, ...]
    max_retries: int
    timeout_ms: int
    enabled: bool
    tier: JobTier
    runtime: JobRuntime
    created_at_unix_ms: int
    updated_at_unix_ms: int
    description: str | None = None
    entry_function: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> WorkflowDefinition:
        if not isinstance(data, Mapping):
            raise TransportError("expected JSON object for WorkflowDefinition")
        raw_steps = data.get("steps", [])
        if not isinstance(raw_steps, list):
            raise TransportError("WorkflowDefinition.steps must be a list")
        return cls(
            tenant_id=int(data["tenant_id"]),
            name=str(data["name"]),
            generation=int(data["generation"]),
            description=str(data["description"]) if data.get("description") is not None else None,
            entry_function=(
                str(data["entry_function"]) if data.get("entry_function") is not None else None
            ),
            steps=tuple(str(s) for s in raw_steps),
            max_retries=int(data["max_retries"]),
            timeout_ms=int(data["timeout_ms"]),
            enabled=bool(data["enabled"]),
            tier=JobTier(_coerce_tier(str(data["tier"]))),
            runtime=JobRuntime(_coerce_runtime(str(data["runtime"]))),
            created_at_unix_ms=int(data["created_at_unix_ms"]),
            updated_at_unix_ms=int(data["updated_at_unix_ms"]),
        )


@dataclass(frozen=True)
class WorkflowListResponse:
    """Response payload for `GET /v1/workflows` and `GET /v1/internal/workflows`."""

    workflows: tuple[WorkflowDefinition, ...] = field(default_factory=tuple)
    count: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> WorkflowListResponse:
        if not isinstance(data, Mapping):
            raise TransportError("expected JSON object for WorkflowListResponse")
        raw = data.get("workflows")
        if not isinstance(raw, list):
            raise TransportError("missing `workflows` list in WorkflowListResponse")
        items = tuple(WorkflowDefinition.from_dict(item) for item in raw)
        count = int(data.get("count", len(items)))
        return cls(workflows=items, count=count)


@dataclass(frozen=True)
class DeleteWorkflowResponse:
    """Response payload for `DELETE /v1/workflows/<name>`."""

    deleted: bool
    tenant_id: int
    name: str
    cancelled_runs: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DeleteWorkflowResponse:
        if not isinstance(data, Mapping):
            raise TransportError("expected JSON object for DeleteWorkflowResponse")
        return cls(
            deleted=bool(data["deleted"]),
            tenant_id=int(data["tenant_id"]),
            name=str(data["name"]),
            cancelled_runs=int(data["cancelled_runs"]),
        )


@dataclass(frozen=True)
class WorkflowStepRecord:
    """Durable checkpoint record for a single step in a workflow run."""

    step_key: str
    attempt: int
    status: WorkflowStepStatus
    updated_at_unix_ms: int
    output_digest: str | None = None
    error: str | None = None
    job_id: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "step_key": self.step_key,
            "attempt": self.attempt,
            "status": self.status.value,
            "updated_at_unix_ms": self.updated_at_unix_ms,
        }
        if self.output_digest is not None:
            out["output_digest"] = self.output_digest
        if self.error is not None:
            out["error"] = self.error
        if self.job_id is not None:
            out["job_id"] = self.job_id
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> WorkflowStepRecord:
        if not isinstance(data, Mapping):
            raise TransportError("expected JSON object for WorkflowStepRecord")
        raw_job_id = data.get("job_id")
        job_id: str | None = None
        if raw_job_id is not None:
            if not isinstance(raw_job_id, str):
                raise TransportError("WorkflowStepRecord.job_id must be a string")
            try:
                job_id = validate_job_id(raw_job_id)
            except ValueError as err:
                raise TransportError(f"invalid WorkflowStepRecord.job_id: {err}") from None
        return cls(
            step_key=str(data["step_key"]),
            attempt=int(data["attempt"]),
            status=WorkflowStepStatus.coerce(str(data["status"])),
            output_digest=(
                str(data["output_digest"]) if data.get("output_digest") is not None else None
            ),
            error=str(data["error"]) if data.get("error") is not None else None,
            job_id=job_id,
            updated_at_unix_ms=int(data["updated_at_unix_ms"]),
        )


@dataclass(frozen=True)
class WorkflowRunRecord:
    """Stored state and step journal for a single workflow run."""

    run_id: str
    tenant_id: int
    workflow_name: str
    workflow_generation: int
    status: WorkflowRunRecordStatus
    created_at_unix_ms: int
    updated_at_unix_ms: int
    idempotency_key: str | None = None
    completed_at_unix_ms: int | None = None
    runner_job_id: str | None = None
    runner_attempt: int = 0
    steps: tuple[WorkflowStepRecord, ...] = field(default_factory=tuple)

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "run_id": self.run_id,
            "tenant_id": self.tenant_id,
            "workflow_name": self.workflow_name,
            "workflow_generation": self.workflow_generation,
            "status": self.status.value,
            "created_at_unix_ms": self.created_at_unix_ms,
            "updated_at_unix_ms": self.updated_at_unix_ms,
            "steps": [step.to_dict() for step in self.steps],
        }
        if self.idempotency_key is not None:
            out["idempotency_key"] = self.idempotency_key
        if self.completed_at_unix_ms is not None:
            out["completed_at_unix_ms"] = self.completed_at_unix_ms
        if self.runner_job_id is not None:
            out["runner_job_id"] = self.runner_job_id
            out["runner_attempt"] = self.runner_attempt
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> WorkflowRunRecord:
        if not isinstance(data, Mapping):
            raise TransportError("expected JSON object for WorkflowRunRecord")
        raw_steps = data.get("steps", [])
        if not isinstance(raw_steps, list):
            raise TransportError("WorkflowRunRecord.steps must be a list")
        raw_runner_job_id = data.get("runner_job_id")
        runner_job_id: str | None = None
        if raw_runner_job_id is not None:
            if not isinstance(raw_runner_job_id, str):
                raise TransportError("WorkflowRunRecord.runner_job_id must be a string")
            try:
                runner_job_id = validate_job_id(raw_runner_job_id)
            except ValueError as err:
                raise TransportError(f"invalid WorkflowRunRecord.runner_job_id: {err}") from None
        raw_runner_attempt = data.get("runner_attempt")
        if raw_runner_attempt is None:
            runner_attempt = 0
        elif (
            isinstance(raw_runner_attempt, bool)
            or not isinstance(raw_runner_attempt, int)
            or raw_runner_attempt < 0
            or raw_runner_attempt > _U32_MAX
        ):
            raise TransportError("invalid WorkflowRunRecord.runner_attempt")
        else:
            runner_attempt = raw_runner_attempt
        return cls(
            run_id=str(data["run_id"]),
            tenant_id=int(data["tenant_id"]),
            workflow_name=str(data["workflow_name"]),
            workflow_generation=int(data["workflow_generation"]),
            status=WorkflowRunRecordStatus.coerce(str(data["status"])),
            idempotency_key=(
                str(data["idempotency_key"]) if data.get("idempotency_key") is not None else None
            ),
            created_at_unix_ms=int(data["created_at_unix_ms"]),
            updated_at_unix_ms=int(data["updated_at_unix_ms"]),
            completed_at_unix_ms=(
                int(data["completed_at_unix_ms"])
                if data.get("completed_at_unix_ms") is not None
                else None
            ),
            runner_job_id=runner_job_id,
            runner_attempt=runner_attempt,
            steps=tuple(WorkflowStepRecord.from_dict(item) for item in raw_steps),
        )


@dataclass(frozen=True)
class WorkflowRunListResponse:
    """Response payload for `GET /v1/workflows/<name>/runs`."""

    runs: tuple[WorkflowRunRecord, ...] = field(default_factory=tuple)
    count: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> WorkflowRunListResponse:
        if not isinstance(data, Mapping):
            raise TransportError("expected JSON object for WorkflowRunListResponse")
        raw = data.get("runs")
        if not isinstance(raw, list):
            raise TransportError("missing `runs` list in WorkflowRunListResponse")
        items = tuple(WorkflowRunRecord.from_dict(item) for item in raw)
        count = int(data.get("count", len(items)))
        return cls(runs=items, count=count)


@dataclass(frozen=True)
class WorkflowStepCheckpointResponse:
    """Response payload for `POST /v1/workflows/<name>/runs/<run_id>/steps/<step_key>`."""

    run_id: str
    tenant_id: int
    workflow_name: str
    run_status: WorkflowRunRecordStatus
    step: WorkflowStepRecord
    completed_at_unix_ms: int | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> WorkflowStepCheckpointResponse:
        if not isinstance(data, Mapping):
            raise TransportError("expected JSON object for WorkflowStepCheckpointResponse")
        step_raw = data.get("step")
        if not isinstance(step_raw, Mapping):
            raise TransportError("missing `step` object in WorkflowStepCheckpointResponse")
        return cls(
            run_id=str(data["run_id"]),
            tenant_id=int(data["tenant_id"]),
            workflow_name=str(data["workflow_name"]),
            run_status=WorkflowRunRecordStatus.coerce(str(data["run_status"])),
            completed_at_unix_ms=(
                int(data["completed_at_unix_ms"])
                if data.get("completed_at_unix_ms") is not None
                else None
            ),
            step=WorkflowStepRecord.from_dict(step_raw),
        )


# ============================================================================
# Client Mixin
# ============================================================================


def _append_tenant_query(path: str, tenant_id: int | None) -> str:
    tid = _validate_non_zero_tenant_id(tenant_id)
    if tid is None:
        return path
    return f"{path}?tenant_id={tid}"


class WorkflowsMixin:
    """Mixin adding `/v1/workflows` and `/v1/internal/workflows` methods onto :class:`Client`."""

    def create_workflow(
        self,
        name: str,
        *,
        tenant_id: int | None = None,
        description: str | None = None,
        entry_function: str | None = None,
        steps: Sequence[str] | None = None,
        max_retries: int | None = None,
        timeout_ms: int | None = None,
        enabled: bool | None = None,
        tier: JobTier | str | None = None,
        runtime: JobRuntime | str | None = None,
    ) -> WorkflowDefinition:
        """Create a workflow definition (`POST /v1/workflows`)."""
        validated_name = validate_workflow_name(name)
        tid = _validate_non_zero_tenant_id(tenant_id)
        payload: dict[str, Any] = {"name": validated_name}
        if tid is not None:
            payload["tenant_id"] = tid
        if description is not None:
            payload["description"] = validate_description(description)
        if entry_function is not None:
            payload["entry_function"] = validate_entry_function(entry_function)
        if steps is not None:
            payload["steps"] = validate_steps_spec(steps)
        if max_retries is not None:
            payload["max_retries"] = validate_workflow_retries(max_retries)
        if timeout_ms is not None:
            payload["timeout_ms"] = validate_workflow_timeout_ms(timeout_ms)
        if enabled is not None:
            if not isinstance(enabled, bool):
                raise ValueError("`enabled` must be a bool")
            payload["enabled"] = enabled
        if tier is not None:
            payload["tier"] = _coerce_tier(tier)
        if runtime is not None:
            payload["runtime"] = _coerce_runtime(runtime)

        resp = self._request(  # type: ignore[attr-defined]
            "POST", "/v1/workflows", json_body=payload, idempotent=False
        )
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/workflows")
        return WorkflowDefinition.from_dict(parsed)

    def list_workflows(self, *, tenant_id: int | None = None) -> WorkflowListResponse:
        """List workflow definitions (`GET /v1/workflows[?tenant_id=<id>]`)."""
        path = _append_tenant_query("/v1/workflows", tenant_id)
        resp = self._request("GET", path)  # type: ignore[attr-defined]
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/workflows")
        return WorkflowListResponse.from_dict(parsed)

    def list_internal_workflows(self, *, tenant_id: int | None = None) -> WorkflowListResponse:
        """Admin-only discovery of workflow definitions (`GET /v1/internal/workflows`)."""
        path = _append_tenant_query("/v1/internal/workflows", tenant_id)
        resp = self._request("GET", path)  # type: ignore[attr-defined]
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/internal/workflows")
        return WorkflowListResponse.from_dict(parsed)

    def get_workflow(self, name: str, *, tenant_id: int | None = None) -> WorkflowDefinition:
        """Fetch a single workflow definition (`GET /v1/workflows/<name>`)."""
        validated_name = validate_workflow_name(name)
        path = _append_tenant_query(f"/v1/workflows/{validated_name}", tenant_id)
        resp = self._request("GET", path)  # type: ignore[attr-defined]
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/workflows/<name>")
        return WorkflowDefinition.from_dict(parsed)

    def patch_workflow(
        self,
        name: str,
        *,
        tenant_id: int | None = None,
        description: str | None = _UNSET,
        entry_function: str | None = _UNSET,
        steps: Sequence[str] | None = _UNSET,
        max_retries: int | None = _UNSET,
        timeout_ms: int | None = _UNSET,
        enabled: bool | None = _UNSET,
        tier: JobTier | str | None = _UNSET,
        runtime: JobRuntime | str | None = _UNSET,
    ) -> WorkflowDefinition:
        """Update mutable fields on a workflow definition (`PATCH /v1/workflows/<name>`).

        Omit ``description`` or ``entry_function`` (default ``_UNSET``) to leave unchanged;
        pass ``None`` explicitly to send JSON ``null`` and clear the field.
        """
        validated_name = validate_workflow_name(name)
        tid = _validate_non_zero_tenant_id(tenant_id)
        payload: dict[str, Any] = {}
        if tid is not None:
            payload["tenant_id"] = tid
        if description is not _UNSET:
            payload["description"] = (
                None if description is None else validate_description(description)
            )
        if entry_function is not _UNSET:
            payload["entry_function"] = (
                None if entry_function is None else validate_entry_function(entry_function)
            )
        if steps is not _UNSET and steps is not None:
            payload["steps"] = validate_steps_spec(steps)
        if max_retries is not _UNSET and max_retries is not None:
            payload["max_retries"] = validate_workflow_retries(max_retries)
        if timeout_ms is not _UNSET and timeout_ms is not None:
            payload["timeout_ms"] = validate_workflow_timeout_ms(timeout_ms)
        if enabled is not _UNSET and enabled is not None:
            if not isinstance(enabled, bool):
                raise ValueError("`enabled` must be a bool")
            payload["enabled"] = enabled
        if tier is not _UNSET and tier is not None:
            payload["tier"] = _coerce_tier(tier)
        if runtime is not _UNSET and runtime is not None:
            payload["runtime"] = _coerce_runtime(runtime)

        path = _append_tenant_query(f"/v1/workflows/{validated_name}", tid)
        resp = self._request(  # type: ignore[attr-defined]
            "PATCH", path, json_body=payload, idempotent=False
        )
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PATCH /v1/workflows/<name>")
        return WorkflowDefinition.from_dict(parsed)

    def delete_workflow(
        self, name: str, *, tenant_id: int | None = None
    ) -> DeleteWorkflowResponse:
        """Delete a workflow definition (`DELETE /v1/workflows/<name>`)."""
        validated_name = validate_workflow_name(name)
        path = _append_tenant_query(f"/v1/workflows/{validated_name}", tenant_id)
        resp = self._request("DELETE", path)  # type: ignore[attr-defined]
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from DELETE /v1/workflows/<name>")
        return DeleteWorkflowResponse.from_dict(parsed)

    def start_workflow_run(
        self,
        name: str,
        *,
        tenant_id: int | None = None,
        idempotency_key: str | None = None,
    ) -> WorkflowRunRecord:
        """Start a workflow run (`POST /v1/workflows/<name>/runs`)."""
        validated_name = validate_workflow_name(name)
        tid = _validate_non_zero_tenant_id(tenant_id)
        payload: dict[str, Any] = {}
        extra_headers: dict[str, str] | None = None
        if tid is not None:
            payload["tenant_id"] = tid
        if idempotency_key is not None:
            idem = validate_idempotency_key(idempotency_key)
            payload["idempotency_key"] = idem
            extra_headers = {"Idempotency-Key": idem}

        path = _append_tenant_query(f"/v1/workflows/{validated_name}/runs", tid)
        resp = self._request(  # type: ignore[attr-defined]
            "POST",
            path,
            json_body=payload,
            extra_headers=extra_headers,
            idempotent=bool(idempotency_key),
        )
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from POST /v1/workflows/<name>/runs")
        return WorkflowRunRecord.from_dict(parsed)

    def list_workflow_runs(
        self, name: str, *, tenant_id: int | None = None
    ) -> WorkflowRunListResponse:
        """List runs for a workflow (`GET /v1/workflows/<name>/runs`)."""
        validated_name = validate_workflow_name(name)
        path = _append_tenant_query(f"/v1/workflows/{validated_name}/runs", tenant_id)
        resp = self._request("GET", path)  # type: ignore[attr-defined]
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/workflows/<name>/runs")
        return WorkflowRunListResponse.from_dict(parsed)

    def get_workflow_run(
        self, name: str, run_id: str, *, tenant_id: int | None = None
    ) -> WorkflowRunRecord:
        """Fetch a single workflow run (`GET /v1/workflows/<name>/runs/<run_id>`)."""
        validated_name = validate_workflow_name(name)
        validated_run_id = validate_run_id(run_id)
        path = _append_tenant_query(
            f"/v1/workflows/{validated_name}/runs/{validated_run_id}", tenant_id
        )
        resp = self._request("GET", path)  # type: ignore[attr-defined]
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from GET /v1/workflows/<name>/runs/<id>")
        return WorkflowRunRecord.from_dict(parsed)

    def cancel_workflow_run(
        self, name: str, run_id: str, *, tenant_id: int | None = None
    ) -> WorkflowRunRecord:
        """Cancel a workflow run (`POST /v1/workflows/<name>/runs/<run_id>/cancel`)."""
        validated_name = validate_workflow_name(name)
        validated_run_id = validate_run_id(run_id)
        path = _append_tenant_query(
            f"/v1/workflows/{validated_name}/runs/{validated_run_id}/cancel", tenant_id
        )
        resp = self._request("POST", path, idempotent=False)  # type: ignore[attr-defined]
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from POST /v1/workflows/<name>/runs/<id>/cancel"
            )
        return WorkflowRunRecord.from_dict(parsed)

    def claim_workflow_runner(
        self,
        name: str,
        run_id: str,
        *,
        job_id: str,
        attempt: int,
        tenant_id: int | None = None,
    ) -> WorkflowRunRecord:
        """Claim runner ownership for a workflow run
        (`POST /v1/workflows/<name>/runs/<run_id>/runner`)."""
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
        resp = self._request(  # type: ignore[attr-defined]
            "POST", path, json_body=payload, idempotent=False
        )
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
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
        """Record or advance a durable step checkpoint
        (`POST /v1/workflows/<name>/runs/<run_id>/steps/<step_key>`)."""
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
        resp = self._request(  # type: ignore[attr-defined]
            "POST", path, json_body=payload, idempotent=False
        )
        parsed = self._try_parse_json(resp)  # type: ignore[attr-defined]
        if not isinstance(parsed, dict):
            raise TransportError(
                "expected JSON object from POST /v1/workflows/<name>/runs/<id>/steps/<key>"
            )
        return WorkflowStepCheckpointResponse.from_dict(parsed)
