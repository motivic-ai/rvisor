"""Data models, enums, and JSON/step-0 key=value parsers for the rvisor Python SDK."""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
import re
from typing import Any, Mapping


_JOB_ID_RE = re.compile(r"^[0-9]+:[0-9]+\Z")
_HEX32_RE = re.compile(r"^[0-9a-fA-F]{32}\Z")
_HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}\Z")


class JobTier(str, Enum):
    """Scheduling tier for a sandbox job."""

    ON_DEMAND = "on-demand"
    SPOT = "spot"

    @classmethod
    def coerce(cls, value: str | JobTier) -> JobTier:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(f"invalid JobTier {value!r} (expected 'on-demand' or 'spot')")


class PreemptionOutcome(str, Enum):
    """Action taken when a reclaimable host evicts a sandbox."""

    MOVE = "move"
    STOP = "stop"
    TERMINATE = "terminate"

    @classmethod
    def coerce(cls, value: str | PreemptionOutcome) -> PreemptionOutcome:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid PreemptionOutcome {value!r} (expected 'move', 'stop', or 'terminate')"
        )


class CreateMode(str, Enum):
    """Create or resume mode for `POST /v1/sandboxes`."""

    CREATE = "create"
    RESUME = "resume"

    @classmethod
    def coerce(cls, value: str | CreateMode) -> CreateMode:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(f"invalid CreateMode {value!r} (expected 'create' or 'resume')")


class SnapshotMode(str, Enum):
    """Snapshot mode for `POST /v1/sandboxes/<id>/snapshot`."""

    STOP = "stop"
    FORK = "fork"
    TEMPLATE = "template"
    PASS = "pass"

    @classmethod
    def coerce(cls, value: str | SnapshotMode) -> SnapshotMode:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid SnapshotMode {value!r} (expected 'stop', 'fork', 'template', or 'pass')"
        )


class TerminateOutcome(str, Enum):
    """Status returned by `POST /v1/sandboxes/<id>/terminate`."""

    DELIVERED = "delivered"
    ALREADY_EXITED = "already_exited"

    @classmethod
    def coerce(cls, value: str | TerminateOutcome) -> TerminateOutcome:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid TerminateOutcome {value!r} (expected 'delivered' or 'already_exited')"
        )


class ExitReason(str, Enum):
    """Reason a sandbox exited (aligned with `rvisor_protocol::ExitReason`)."""

    EXITED = "exited"
    STOPPED = "stopped"
    SIGNALED = "signaled"
    MOVED = "moved"
    KILLED = "killed"
    FAILED = "failed"
    PREEMPTED = "preempted"
    UNKNOWN = "unknown"

    @classmethod
    def coerce(cls, value: str | ExitReason) -> ExitReason:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        return cls.UNKNOWN


def validate_job_id(job_id: str) -> str:
    """Validate `<shard>:<sequence>` job identifier."""
    trimmed = job_id.strip()
    if not _JOB_ID_RE.match(trimmed):
        raise ValueError(f"invalid job_id {job_id!r} (expected '<shard>:<sequence>')")
    shard_s, seq_s = trimmed.split(":", 1)
    shard = int(shard_s)
    seq = int(seq_s)
    if shard > 0xFFFF or seq > 0xFFFF_FFFF_FFFF_FFFF:
        raise ValueError(f"job_id out of range: {job_id!r}")
    return f"{shard}:{seq}"


def validate_request_id(request_id: str) -> str:
    """Validate a 32-hex-character (16-byte) idempotency request ID."""
    trimmed = request_id.strip()
    if not _HEX32_RE.match(trimmed):
        raise ValueError(f"invalid request_id {request_id!r} (expected 32 hex chars)")
    return trimmed.lower()


def validate_digest(digest: str, label: str = "digest") -> str:
    """Validate a 64-hex-character (32-byte BLAKE3) digest."""
    trimmed = digest.strip()
    if not _HEX64_RE.match(trimmed):
        raise ValueError(f"invalid {label} {digest!r} (expected 64 hex chars)")
    return trimmed.lower()


def parse_kv_lines(text: str) -> dict[str, str]:
    """Parse step-0 `key=value\\n` plain-text responses."""
    out: dict[str, str] = {}
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or "=" not in line:
            continue
        k, v = line.split("=", 1)
        key = k.strip()
        if key:
            out[key] = v.strip()
    return out


def _opt_int(data: Mapping[str, Any], *keys: str) -> int | None:
    for key in keys:
        if key in data and data[key] is not None:
            val = data[key]
            if isinstance(val, bool):
                continue
            return int(val)
    return None


def _opt_bool(data: Mapping[str, Any], *keys: str) -> bool | None:
    for key in keys:
        if key in data and data[key] is not None:
            val = data[key]
            if isinstance(val, bool):
                return val
            if isinstance(val, str):
                low = val.strip().lower()
                if low in ("true", "1", "yes"):
                    return True
                if low in ("false", "0", "no"):
                    return False
    return None


def _opt_str(data: Mapping[str, Any], *keys: str) -> str | None:
    for key in keys:
        if key in data and data[key] is not None:
            return str(data[key])
    return None


@dataclass(frozen=True)
class HealthStatus:
    """Response from `GET /healthz`."""

    status: str

    @property
    def ok(self) -> bool:
        return self.status.strip().lower() == "ok"


@dataclass(frozen=True)
class SandboxExit:
    """Terminal exit record for a sandbox."""

    reason: ExitReason
    exit_code: int
    exited_at_unix_ms: int
    exit_count: int = 1

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> SandboxExit:
        reason = ExitReason.coerce(str(data.get("reason", "exited")))
        exit_code = int(data.get("exit_code", 0))
        exited_at = int(data.get("exited_at_unix_ms", 0))
        exit_count = int(data.get("exit_count", 1))
        return cls(
            reason=reason,
            exit_code=exit_code,
            exited_at_unix_ms=exited_at,
            exit_count=exit_count,
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "reason": self.reason.value,
            "exit_code": self.exit_code,
            "exited_at_unix_ms": self.exited_at_unix_ms,
            "exit_count": self.exit_count,
        }


@dataclass(frozen=True)
class SandboxInfo:
    """Structured metadata returned for a sandbox by the HTTP API."""

    job_id: str
    state: str
    worker_id: int | None = None
    attempt: int | None = None
    epoch: int | None = None
    control_endpoint: str | None = None
    tier: JobTier | None = None
    preemption_outcome: PreemptionOutcome | None = None
    image: str | None = None
    manifest_digest: str | None = None
    spec_digest: str | None = None
    image_digest: str | None = None
    exit: SandboxExit | None = None

    @property
    def id(self) -> str:
        """Canonical `<shard>:<sequence>` job identifier."""
        return self.job_id

    @property
    def sandbox_id(self) -> str:
        """Legacy alias for `job_id`."""
        return self.job_id

    @property
    def is_exited(self) -> bool:
        return self.exit is not None or self.state.lower() in (
            "exited",
            "terminated",
            "stopped",
            "failed",
        )

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> SandboxInfo:
        raw_id = _opt_str(data, "job_id", "sandbox_id")
        if not raw_id:
            raise ValueError("sandbox response missing 'job_id' (or 'sandbox_id')")
        job_id = validate_job_id(raw_id)
        state = _opt_str(data, "state") or "unknown"

        tier_raw = _opt_str(data, "tier")
        tier = JobTier.coerce(tier_raw) if tier_raw else None

        po_raw = _opt_str(data, "preemption_outcome")
        preemption_outcome = PreemptionOutcome.coerce(po_raw) if po_raw else None

        exit_obj = data.get("exit")
        exit_info: SandboxExit | None = None
        if isinstance(exit_obj, Mapping):
            exit_info = SandboxExit.from_dict(exit_obj)
        elif "exit_code" in data and data["exit_code"] is not None:
            exit_info = SandboxExit(
                reason=ExitReason.coerce(str(data.get("exit_reason", "exited"))),
                exit_code=int(data["exit_code"]),
                exited_at_unix_ms=int(data.get("exited_at_unix_ms", 0)),
                exit_count=int(data.get("exit_count", 1)),
            )

        return cls(
            job_id=job_id,
            state=state,
            worker_id=_opt_int(data, "worker_id"),
            attempt=_opt_int(data, "attempt"),
            epoch=_opt_int(data, "epoch"),
            control_endpoint=_opt_str(data, "control_endpoint"),
            tier=tier,
            preemption_outcome=preemption_outcome,
            image=_opt_str(data, "image"),
            manifest_digest=_opt_str(data, "manifest_digest"),
            spec_digest=_opt_str(data, "spec_digest"),
            image_digest=_opt_str(data, "image_digest"),
            exit=exit_info,
        )

    @classmethod
    def from_kv_text(cls, text: str) -> SandboxInfo:
        kv = parse_kv_lines(text)
        data: dict[str, Any] = dict(kv)
        return cls.from_dict(data)

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "job_id": self.job_id,
            "state": self.state,
        }
        if self.worker_id is not None:
            out["worker_id"] = self.worker_id
        if self.attempt is not None:
            out["attempt"] = self.attempt
        if self.epoch is not None:
            out["epoch"] = self.epoch
        if self.control_endpoint is not None:
            out["control_endpoint"] = self.control_endpoint
        if self.tier is not None:
            out["tier"] = self.tier.value
        if self.preemption_outcome is not None:
            out["preemption_outcome"] = self.preemption_outcome.value
        if self.image is not None:
            out["image"] = self.image
        if self.manifest_digest is not None:
            out["manifest_digest"] = self.manifest_digest
        if self.spec_digest is not None:
            out["spec_digest"] = self.spec_digest
        if self.image_digest is not None:
            out["image_digest"] = self.image_digest
        if self.exit is not None:
            out["exit"] = self.exit.to_dict()
        return out


@dataclass(frozen=True)
class WorkerInfo:
    """Worker status returned by `GET /v1/workers`."""

    worker_id: int
    state: str
    endpoint: str | None = None
    arch: str | None = None
    reclaimable: bool | None = None
    draining: bool | None = None
    cpu_millis_total: int | None = None
    cpu_millis_available: int | None = None
    memory_mib_total: int | None = None
    memory_mib_available: int | None = None
    active_jobs: int | None = None
    capacity: int | None = None
    lease_term: int | None = None
    identity: str | None = None

    @property
    def active_sandboxes(self) -> int | None:
        """Legacy alias for `active_jobs`."""
        return self.active_jobs

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> WorkerInfo:
        wid = _opt_int(data, "worker_id", "id")
        if wid is None:
            raise ValueError("worker response missing 'worker_id'")
        return cls(
            worker_id=wid,
            state=_opt_str(data, "state") or "unknown",
            endpoint=_opt_str(data, "endpoint", "addr", "listen_addr"),
            arch=_opt_str(data, "arch"),
            reclaimable=_opt_bool(data, "reclaimable"),
            draining=_opt_bool(data, "draining"),
            cpu_millis_total=_opt_int(data, "cpu_millis_total", "cpu_millis"),
            cpu_millis_available=_opt_int(data, "cpu_millis_available"),
            memory_mib_total=_opt_int(data, "memory_mib_total", "memory_mib"),
            memory_mib_available=_opt_int(data, "memory_mib_available"),
            active_jobs=_opt_int(data, "active_jobs", "active_sandboxes"),
            capacity=_opt_int(data, "capacity"),
            lease_term=_opt_int(data, "lease_term"),
            identity=_opt_str(data, "identity"),
        )


@dataclass(frozen=True)
class TerminateResponse:
    """Response from `POST /v1/sandboxes/<id>/terminate`."""

    job_id: str
    status: TerminateOutcome

    @property
    def id(self) -> str:
        return self.job_id

    @classmethod
    def from_dict(
        cls,
        data: Mapping[str, Any],
        *,
        fallback_job_id: str | None = None,
    ) -> TerminateResponse:
        raw_id = _opt_str(data, "job_id", "sandbox_id") or fallback_job_id
        if not raw_id:
            raise ValueError("terminate response missing 'job_id' (or 'sandbox_id')")
        status_raw = _opt_str(data, "status") or "delivered"
        return cls(
            job_id=validate_job_id(raw_id),
            status=TerminateOutcome.coerce(status_raw),
        )

    @classmethod
    def from_kv_text(
        cls,
        text: str,
        *,
        fallback_job_id: str | None = None,
    ) -> TerminateResponse:
        return cls.from_dict(parse_kv_lines(text), fallback_job_id=fallback_job_id)


@dataclass(frozen=True)
class ExecResult:
    """Result of executing a command inside a sandbox (`POST /v1/sandboxes/<id>/exec`)."""

    exit_code: int
    stdout: str = ""
    stderr: str = ""
    snapshot_id: str | None = None

    @property
    def ok(self) -> bool:
        return self.exit_code == 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ExecResult:
        raw_code = data.get("exit_code")
        if raw_code is None or isinstance(raw_code, bool):
            raise ValueError("exec response missing integer 'exit_code'")
        raw_stdout = data.get("stdout")
        raw_stderr = data.get("stderr")
        return cls(
            exit_code=int(raw_code),
            stdout="" if raw_stdout is None else str(raw_stdout),
            stderr="" if raw_stderr is None else str(raw_stderr),
            snapshot_id=_opt_str(data, "snapshot_id"),
        )


@dataclass(frozen=True)
class Snapshot:
    """Snapshot descriptor returned by `POST /v1/sandboxes/<id>/snapshot`."""

    snapshot_id: str
    manifest_digest: str
    source_job_id: str | None = None
    mode: SnapshotMode | None = None
    metadata: dict[str, Any] = field(default_factory=dict)

    @property
    def id(self) -> str:
        return self.snapshot_id

    @classmethod
    def from_dict(
        cls,
        data: Mapping[str, Any],
        *,
        source_job_id: str | None = None,
        mode: SnapshotMode | None = None,
    ) -> Snapshot:
        snap_id = _opt_str(data, "snapshot_id")
        digest = _opt_str(data, "manifest_digest")
        if not snap_id or not digest:
            raise ValueError("snapshot response missing 'snapshot_id' or 'manifest_digest'")
        return cls(
            snapshot_id=snap_id,
            manifest_digest=digest,
            source_job_id=source_job_id,
            mode=mode,
        )


@dataclass(frozen=True)
class FrontendSandboxesSummary:
    """Summary counters from `GET /v1/frontend/sandboxes`."""

    total: int
    pending: int
    placed: int
    running: int
    exited: int
    shard_count: int = 1

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FrontendSandboxesSummary:
        sc = _opt_int(data, "shard_count")
        return cls(
            total=_opt_int(data, "total") or 0,
            pending=_opt_int(data, "pending") or 0,
            placed=_opt_int(data, "placed") or 0,
            running=_opt_int(data, "running") or 0,
            exited=_opt_int(data, "exited") or 0,
            shard_count=1 if sc is None else sc,
        )


@dataclass(frozen=True)
class FrontendSandboxItem:
    """Sandbox display view returned by `/v1/frontend/sandboxes` and `/v1/frontend/sandboxes/<id>`."""

    info: SandboxInfo
    tenant_id: int | None = None
    cpu_millis: int | None = None
    memory_mib: int | None = None

    @property
    def id(self) -> str:
        return self.info.job_id

    @property
    def job_id(self) -> str:
        return self.info.job_id

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FrontendSandboxItem:
        return cls(
            info=SandboxInfo.from_dict(data),
            tenant_id=_opt_int(data, "tenant_id"),
            cpu_millis=_opt_int(data, "cpu_millis"),
            memory_mib=_opt_int(data, "memory_mib"),
        )


@dataclass(frozen=True)
class FrontendSandboxesResponse:
    """Response from `GET /v1/frontend/sandboxes`."""

    surface: str
    sandboxes: tuple[FrontendSandboxItem, ...]
    summary: FrontendSandboxesSummary

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FrontendSandboxesResponse:
        raw_items = data.get("sandboxes")
        if not isinstance(raw_items, list):
            raise ValueError("frontend sandboxes response missing 'sandboxes' array")
        raw_summary = data.get("summary")
        summary = (
            FrontendSandboxesSummary.from_dict(raw_summary)
            if isinstance(raw_summary, Mapping)
            else FrontendSandboxesSummary(0, 0, 0, 0, 0, 1)
        )
        return cls(
            surface=_opt_str(data, "surface") or "frontend_readonly_v1",
            sandboxes=tuple(FrontendSandboxItem.from_dict(item) for item in raw_items),
            summary=summary,
        )


@dataclass(frozen=True)
class FrontendSandboxResponse:
    """Response from `GET /v1/frontend/sandboxes/<id>`."""

    surface: str
    sandbox: FrontendSandboxItem

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FrontendSandboxResponse:
        return cls(
            surface=_opt_str(data, "surface") or "frontend_readonly_v1",
            sandbox=FrontendSandboxItem.from_dict(data),
        )


@dataclass(frozen=True)
class FrontendWorkersSummary:
    """Summary counters from `GET /v1/frontend/workers`."""

    total: int
    ready: int
    draining: int
    reclaimable: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FrontendWorkersSummary:
        return cls(
            total=_opt_int(data, "total") or 0,
            ready=_opt_int(data, "ready") or 0,
            draining=_opt_int(data, "draining") or 0,
            reclaimable=_opt_int(data, "reclaimable") or 0,
        )


@dataclass(frozen=True)
class FrontendWorkersResponse:
    """Response from `GET /v1/frontend/workers`."""

    surface: str
    workers: tuple[WorkerInfo, ...]
    summary: FrontendWorkersSummary

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FrontendWorkersResponse:
        raw_items = data.get("workers")
        if not isinstance(raw_items, list):
            raise ValueError("frontend workers response missing 'workers' array")
        raw_summary = data.get("summary")
        summary = (
            FrontendWorkersSummary.from_dict(raw_summary)
            if isinstance(raw_summary, Mapping)
            else FrontendWorkersSummary(0, 0, 0, 0)
        )
        return cls(
            surface=_opt_str(data, "surface") or "frontend_readonly_v1",
            workers=tuple(WorkerInfo.from_dict(item) for item in raw_items),
            summary=summary,
        )


@dataclass(frozen=True)
class TierQuotaConfig:
    """Configured limits for one job tier (`on-demand` or `spot`)."""

    max_concurrent_jobs: int
    max_create_rate_per_sec: int
    burst: int
    max_memory_mib: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TierQuotaConfig:
        return cls(
            max_concurrent_jobs=_opt_int(data, "max_concurrent_jobs") or 0,
            max_create_rate_per_sec=_opt_int(data, "max_create_rate_per_sec") or 0,
            burst=_opt_int(data, "burst") or 0,
            max_memory_mib=_opt_int(data, "max_memory_mib") or 0,
        )


@dataclass(frozen=True)
class ShardQuotaUsage:
    """Active job and memory usage on one shard."""

    active_jobs: int
    active_memory_mib: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ShardQuotaUsage:
        return cls(
            active_jobs=_opt_int(data, "active_jobs") or 0,
            active_memory_mib=_opt_int(data, "active_memory_mib") or 0,
        )


@dataclass(frozen=True)
class TierQuotaUsage:
    """Quota configuration and live active usage for one tier of a tenant."""

    configured: TierQuotaConfig
    per_shard_max_concurrent_jobs: int
    per_shard_max_memory_mib: int
    active_jobs: int
    active_memory_mib: int
    per_shard: dict[int, ShardQuotaUsage] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TierQuotaUsage:
        raw_cfg = data.get("configured")
        cfg = (
            TierQuotaConfig.from_dict(raw_cfg)
            if isinstance(raw_cfg, Mapping)
            else TierQuotaConfig(0, 0, 0, 0)
        )
        per_shard: dict[int, ShardQuotaUsage] = {}
        raw_shards = data.get("per_shard")
        if isinstance(raw_shards, Mapping):
            for k, v in raw_shards.items():
                if isinstance(v, Mapping):
                    try:
                        per_shard[int(k)] = ShardQuotaUsage.from_dict(v)
                    except (TypeError, ValueError):
                        pass
        return cls(
            configured=cfg,
            per_shard_max_concurrent_jobs=_opt_int(data, "per_shard_max_concurrent_jobs") or 0,
            per_shard_max_memory_mib=_opt_int(data, "per_shard_max_memory_mib") or 0,
            active_jobs=_opt_int(data, "active_jobs") or 0,
            active_memory_mib=_opt_int(data, "active_memory_mib") or 0,
            per_shard=per_shard,
        )


@dataclass(frozen=True)
class TenantQuotaSnapshot:
    """Snapshot of one tenant's configured and active quotas."""

    tenant_id: int
    name: str
    quota_mode: str
    enabled: bool
    shard_count: int
    home_shard: int | None
    on_demand: TierQuotaUsage
    spot: TierQuotaUsage

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TenantQuotaSnapshot:
        tid = _opt_int(data, "tenant_id")
        if tid is None:
            raise ValueError("quota snapshot missing 'tenant_id'")
        raw_od = data.get("on_demand")
        raw_sp = data.get("spot")
        enabled_opt = _opt_bool(data, "enabled")
        sc = _opt_int(data, "shard_count")
        return cls(
            tenant_id=tid,
            name=_opt_str(data, "name") or "default",
            quota_mode=_opt_str(data, "quota_mode") or "home_shard",
            enabled=True if enabled_opt is None else enabled_opt,
            shard_count=1 if sc is None else sc,
            home_shard=_opt_int(data, "home_shard"),
            on_demand=(
                TierQuotaUsage.from_dict(raw_od)
                if isinstance(raw_od, Mapping)
                else TierQuotaUsage(TierQuotaConfig(0, 0, 0, 0), 0, 0, 0, 0)
            ),
            spot=(
                TierQuotaUsage.from_dict(raw_sp)
                if isinstance(raw_sp, Mapping)
                else TierQuotaUsage(TierQuotaConfig(0, 0, 0, 0), 0, 0, 0, 0)
            ),
        )


@dataclass(frozen=True)
class FrontendQuotasResponse:
    """Response from `GET /v1/frontend/quotas`."""

    surface: str
    quotas: tuple[TenantQuotaSnapshot, ...]

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FrontendQuotasResponse:
        raw_items = data.get("quotas")
        if not isinstance(raw_items, list):
            raise ValueError("frontend quotas response missing 'quotas' array")
        return cls(
            surface=_opt_str(data, "surface") or "frontend_readonly_v1",
            quotas=tuple(TenantQuotaSnapshot.from_dict(item) for item in raw_items),
        )
