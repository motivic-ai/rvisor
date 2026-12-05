"""Data models, enums, and JSON/step-0 key=value parsers for the rvisor Python SDK."""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
import math
import re
from typing import Any, Literal, Mapping, Sequence

TierLiteral = Literal["on-demand", "spot", "batch"]
RuntimeLiteral = Literal["warden", "vivid", "bare"]
SnapshotModeLiteral = Literal["stop", "live", "fork", "template", "pass"]
PreemptionLiteral = Literal["move", "stop", "terminate"]
TunnelAuthLiteral = Literal["public", "token"]
GuestOsLiteral = Literal["linux"]
GuestArchLiteral = Literal["x86_64", "arm64"]
AuthModeLiteral = Literal["public", "token"]

from .ids import (
    ID_PREFIX_CERT,
    ID_PREFIX_CRON,
    ID_PREFIX_SNAP,
    ID_PREFIX_TUNNEL,
    parse_job_id,
    parse_worker_id,
    validate_opaque_id,
)


BINARY_VERSION: int = 1
BINARY_VERSION_TAG: str = "v1"
X_RVISOR_BINARY_VERSION_HEADER: str = "X-Rvisor-Binary-Version"
VERSION_ENDPOINT_PATH: str = "/internal/v1/version"
SANDBOXES_PATH_PREFIX: str = "/v1/sandboxes/"

MIN_VCPU_MILLIS: int = 125
MIN_RAM_MIB: int = 256
MIN_DISK_MIB: int = 10_240
MAX_REGION_NAME_LEN: int = 32
MAX_FALLBACK_REGIONS: int = 16
MAX_CPU_CAPS: int = 64
MAX_CPU_TOKEN_LEN: int = 64
ATTACH_SESSION_ID_HEX_LEN: int = 32
_U32_MAX: int = 0xFFFF_FFFF
_U64_MAX: int = 0xFFFF_FFFF_FFFF_FFFF

_HEX32_RE = re.compile(r"^[0-9a-fA-F]{32}\Z")
_HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}\Z")
_REGION_RE = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,30}[a-z0-9])?\Z")
_CPU_TOKEN_RE = re.compile(r"^[A-Za-z0-9_-]{1,64}\Z")


class JobTier(str, Enum):
    """Scheduling tier for a job (`on-demand`, `spot`, `batch`; Issue #210)."""

    ON_DEMAND = "on-demand"
    SPOT = "spot"
    BATCH = "batch"

    @classmethod
    def coerce(cls, value: str | JobTier) -> JobTier:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid JobTier {value!r} (expected 'on-demand', 'spot', or 'batch')"
        )


class JobRuntime(str, Enum):
    """Isolation runtime for a job (`warden`, `vivid`, `bare`; Issue #210 / #1919)."""

    WARDEN = "warden"
    VIVID = "vivid"
    BARE = "bare"

    @classmethod
    def coerce(cls, value: str | JobRuntime) -> JobRuntime:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid JobRuntime {value!r} (expected 'warden', 'vivid', or 'bare')"
        )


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
    """Create, clone, or resume mode for `POST /v1/sandboxes`."""

    CREATE = "create"
    CLONE = "clone"
    RESUME = "resume"

    @classmethod
    def coerce(cls, value: str | CreateMode) -> CreateMode:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid CreateMode {value!r} (expected 'create', 'clone', or 'resume')"
        )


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
        if normalized == "live":
            return cls.FORK
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid SnapshotMode {value!r} (expected 'stop', 'live', 'fork', 'template', or 'pass')"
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
    """Validate a job identifier (`job-` and 16 characters) and return it unchanged."""
    try:
        parse_job_id(job_id)
    except ValueError as err:
        raise ValueError(f"invalid job_id: {err}") from None
    return job_id


def validate_worker_id(worker_id: str) -> str:
    """Validate a worker identifier (`worker-` and 13 characters) and return it unchanged."""
    try:
        parse_worker_id(worker_id)
    except ValueError as err:
        raise ValueError(f"invalid worker_id: {err}") from None
    return worker_id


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


def validate_snapshot_id(snapshot_id: str, label: str = "snapshot_id") -> str:
    """Validate an opaque `snap-*` snapshot ID."""
    if not isinstance(snapshot_id, str):
        raise ValueError(f"invalid {label} {snapshot_id!r} (expected snap-* string)")
    return validate_opaque_id(ID_PREFIX_SNAP, snapshot_id)


def validate_cert_id(cert_id: str, label: str = "cert_id") -> str:
    """Validate an opaque `cert-*` certificate ID."""
    if not isinstance(cert_id, str):
        raise ValueError(f"invalid {label} {cert_id!r} (expected cert-* string)")
    return validate_opaque_id(ID_PREFIX_CERT, cert_id)


def validate_cron_id(trigger_id: str, label: str = "trigger_id") -> str:
    """Validate an opaque `cron-*` cron trigger ID."""
    if not isinstance(trigger_id, str):
        raise ValueError(f"invalid {label} {trigger_id!r} (expected cron-* string)")
    return validate_opaque_id(ID_PREFIX_CRON, trigger_id)


def validate_regions(regions: Sequence[str]) -> list[str]:
    """Validate an ordered multi-region preference list (`#2902`)."""
    if isinstance(regions, (str, bytes)):
        raise ValueError("regions must be a sequence of region strings, not a bare string")
    out: list[str] = []
    seen: set[str] = set()
    for raw in regions:
        if not isinstance(raw, str) or not raw or any(ch.isspace() or ord(ch) < 32 for ch in raw):
            raise ValueError(
                f"invalid region {raw!r}: must be a non-empty string without whitespace or control chars"
            )
        if not _REGION_RE.match(raw):
            raise ValueError(
                f"invalid region {raw!r}: must be 1..={MAX_REGION_NAME_LEN} lowercase [a-z0-9-] without leading/trailing '-'"
            )
        if raw in seen:
            raise ValueError(f"duplicate region {raw!r} in regions")
        seen.add(raw)
        out.append(raw)
    if len(out) > MAX_FALLBACK_REGIONS:
        raise ValueError(
            f"regions may contain at most {MAX_FALLBACK_REGIONS} entries, got {len(out)}"
        )
    return out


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


def _opt_worker_id(data: Mapping[str, Any], *keys: str) -> str | None:
    for key in keys:
        if data.get(key) is not None:
            return validate_worker_id(data[key])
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
class VersionInfo:
    """Response from `GET /v1/version`."""

    binary_version: int
    binary_version_tag: str
    protocol_version: int | None = None
    record_version: int | None = None
    header_tag: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any], *, header_tag: str | None = None) -> VersionInfo:
        raw_ver = data.get("binary_version")
        if isinstance(raw_ver, bool) or not isinstance(raw_ver, int) or raw_ver < 0:
            raise ValueError(f"missing or invalid binary_version: {raw_ver!r}")
        raw_tag = data.get("binary_version_tag")
        if not isinstance(raw_tag, str) or not raw_tag.strip():
            raise ValueError(f"missing or invalid binary_version_tag: {raw_tag!r}")
        return cls(
            binary_version=raw_ver,
            binary_version_tag=raw_tag.strip(),
            protocol_version=_opt_int(data, "protocol_version"),
            record_version=_opt_int(data, "record_version"),
            header_tag=header_tag,
        )

    @classmethod
    def from_text(cls, text: str, *, header_tag: str | None = None) -> VersionInfo:
        tag = text.strip()
        if not tag.startswith("v") or len(tag) < 2 or not (tag[1:].isascii() and tag[1:].isdigit()):
            raise ValueError(f"invalid plain-text /v1/version payload {tag!r}: expected 'v<N>'")
        return cls(
            binary_version=int(tag[1:]),
            binary_version_tag=tag,
            header_tag=header_tag,
        )


class GuestArch(str, Enum):
    """Target guest CPU architecture (`x86_64` or `aarch64`)."""

    X86_64 = "x86_64"
    AARCH64 = "aarch64"

    @classmethod
    def coerce(cls, value: str | GuestArch) -> GuestArch:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid guest architecture {value!r} (expected 'x86_64' or 'aarch64')")
        for member in cls:
            if member.value == value:
                return member
        raise ValueError(f"invalid guest architecture {value!r} (expected 'x86_64' or 'aarch64')")


class GuestOs(str, Enum):
    """Target guest operating system (`linux`)."""

    LINUX = "linux"

    @classmethod
    def coerce(cls, value: str | GuestOs) -> GuestOs:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid guest OS {value!r} (expected 'linux')")
        for member in cls:
            if member.value == value:
                return member
        raise ValueError(f"invalid guest OS {value!r} (expected 'linux')")


def _is_ascii_graphic(value: str) -> bool:
    return bool(value) and all(0x21 <= ord(ch) <= 0x7E for ch in value)


def _vcpus_to_millis(value: float, label: str = "vcpus") -> int:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"{label} must be a finite positive number, got {value!r}")
    f = float(value)
    if not math.isfinite(f) or f <= 0.0:
        raise ValueError(f"{label} must be finite and positive, got {value!r}")
    scaled = int(round(f * 1000.0))
    if scaled < 1 or scaled > _U32_MAX:
        raise ValueError(f"{label} out of range: {value!r}")
    return scaled


def _cpu_perf_to_hundredths(value: float) -> int:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"cpu_perf must be a finite positive number, got {value!r}")
    f = float(value)
    if not math.isfinite(f) or f <= 0.0:
        raise ValueError(f"cpu_perf must be finite and strictly positive, got {value!r}")
    scaled = int(round(f * 100.0))
    if scaled < 1 or scaled > _U32_MAX:
        raise ValueError(f"cpu_perf out of range: {value!r}")
    return scaled


def _require_non_bool_int(value: Any, label: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{label} must be an integer, got {value!r}")
    return value


@dataclass(frozen=True)
class GpuConstraint:
    """GPU device requirement for scheduling (`#794`)."""

    kind: str
    count: int = 1

    def validate(self) -> None:
        if not isinstance(self.kind, str) or not _is_ascii_graphic(self.kind):
            raise ValueError(f"invalid gpu kind {self.kind!r} (must be non-empty ASCII graphic)")
        cnt = _require_non_bool_int(self.count, "gpu.count")
        if cnt < 1 or cnt > 0xFFFF:
            raise ValueError(f"invalid gpu count {cnt} (must be 1..65535)")

    def to_dict(self) -> dict[str, Any]:
        self.validate()
        return {"kind": self.kind, "count": int(self.count)}


@dataclass(frozen=True)
class SchedulingConstraints:
    """Canonical `#794` scheduling constraints and resource bounds for `POST /v1/sandboxes`."""

    arch: str | GuestArch | None = None
    os: str | GuestOs = GuestOs.LINUX
    cpu_caps: Sequence[str] = ()
    cpu_perf: float | None = None
    cpu_class: str | None = None
    gpu: GpuConstraint | None = None
    region: str | None = None
    vcpus: float = 0.125
    vcpus_limit: float | None = None
    ram_mib: int = MIN_RAM_MIB
    ram_mib_limit: int | None = None
    disk_mib: int = MIN_DISK_MIB
    sensitive: bool = False

    def validate(self) -> None:
        if self.arch is not None:
            GuestArch.coerce(self.arch)
        GuestOs.coerce(self.os)

        vcpus_millis = _vcpus_to_millis(self.vcpus, "vcpus")
        if vcpus_millis < MIN_VCPU_MILLIS:
            raise ValueError(
                f"vcpu request {vcpus_millis}m is below minimum {MIN_VCPU_MILLIS}m"
            )
        if self.vcpus_limit is not None:
            vcpus_limit_millis = _vcpus_to_millis(self.vcpus_limit, "vcpus_limit")
            if vcpus_limit_millis < vcpus_millis:
                raise ValueError(
                    f"vcpu limit {vcpus_limit_millis}m is below requested {vcpus_millis}m"
                )
        else:
            vcpus_limit_millis = vcpus_millis

        ram_req = _require_non_bool_int(self.ram_mib, "ram_mib")
        if ram_req < MIN_RAM_MIB:
            raise ValueError(f"ram request {ram_req} MiB is below minimum {MIN_RAM_MIB} MiB")
        if self.ram_mib_limit is not None:
            ram_lim = _require_non_bool_int(self.ram_mib_limit, "ram_mib_limit")
            if ram_lim < ram_req:
                raise ValueError(f"ram limit {ram_lim} MiB is below requested {ram_req} MiB")
        else:
            ram_lim = ram_req

        disk = _require_non_bool_int(self.disk_mib, "disk_mib")
        if disk < MIN_DISK_MIB:
            raise ValueError(f"disk request {disk} MiB is below minimum {MIN_DISK_MIB} MiB")

        if not isinstance(self.sensitive, bool):
            raise ValueError(f"sensitive must be a bool, got {self.sensitive!r}")
        if self.sensitive and (vcpus_limit_millis > vcpus_millis or ram_lim > ram_req):
            raise ValueError(
                "sensitive sandboxes cannot burst (vcpu and ram limits must equal requested)"
            )

        if self.gpu is not None:
            if not isinstance(self.gpu, GpuConstraint):
                raise ValueError(f"gpu must be a GpuConstraint, got {self.gpu!r}")
            self.gpu.validate()

        if self.region is not None:
            if (
                not isinstance(self.region, str)
                or len(self.region) > MAX_REGION_NAME_LEN
                or not _REGION_RE.match(self.region)
            ):
                raise ValueError(f"invalid logical region name {self.region!r}")

        if isinstance(self.cpu_caps, (str, bytes)):
            raise ValueError("cpu_caps must be a sequence of strings, not a bare string/bytes")
        caps_list = list(self.cpu_caps)
        if len(caps_list) > MAX_CPU_CAPS:
            raise ValueError(f"too many cpu_caps: {len(caps_list)} exceeds maximum {MAX_CPU_CAPS}")
        seen_caps: set[str] = set()
        for cap in caps_list:
            if not isinstance(cap, str) or not _CPU_TOKEN_RE.match(cap):
                raise ValueError(f"invalid cpu capability {cap!r}")
            if cap in seen_caps:
                raise ValueError(f"duplicate cpu capability {cap!r}")
            seen_caps.add(cap)

        if self.cpu_class is not None:
            if not isinstance(self.cpu_class, str) or not _CPU_TOKEN_RE.match(self.cpu_class):
                raise ValueError(f"invalid cpu class {self.cpu_class!r}")

        if self.cpu_perf is not None:
            _cpu_perf_to_hundredths(self.cpu_perf)

    def to_payload_fields(self) -> dict[str, Any]:
        """Validate and serialize to top-level `POST /v1/sandboxes` JSON fields."""
        self.validate()
        out: dict[str, Any] = {}
        if self.arch is not None:
            out["arch"] = GuestArch.coerce(self.arch).value
        out["os"] = GuestOs.coerce(self.os).value
        caps_list = list(self.cpu_caps)
        if caps_list:
            out["cpu_caps"] = caps_list
        if self.cpu_perf is not None:
            out["cpu_perf"] = _cpu_perf_to_hundredths(self.cpu_perf) / 100.0
        if self.cpu_class is not None:
            out["cpu_class"] = self.cpu_class
        if self.gpu is not None:
            out["gpu"] = self.gpu.to_dict()
        if self.region is not None:
            out["region"] = self.region

        vcpus_millis = _vcpus_to_millis(self.vcpus, "vcpus")
        out["vcpus"] = vcpus_millis / 1000.0
        if self.vcpus_limit is not None:
            vcpus_limit_millis = _vcpus_to_millis(self.vcpus_limit, "vcpus_limit")
            if vcpus_limit_millis > vcpus_millis:
                out["vcpus_limit"] = vcpus_limit_millis / 1000.0

        out["ram_mib"] = int(self.ram_mib)
        if self.ram_mib_limit is not None and int(self.ram_mib_limit) > int(self.ram_mib):
            out["ram_mib_limit"] = int(self.ram_mib_limit)

        out["disk_mib"] = int(self.disk_mib)
        if self.sensitive:
            out["sensitive"] = True
        return out


class AttachTicketKind(str, Enum):
    """Interactive attach session kind (`pty` or `exec`)."""

    PTY = "pty"
    EXEC = "exec"

    @classmethod
    def coerce(cls, value: str | AttachTicketKind) -> AttachTicketKind:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid attach kind {value!r} (expected 'pty' or 'exec')")
        for member in cls:
            if member.value == value:
                return member
        raise ValueError(f"invalid attach kind {value!r} (expected 'pty' or 'exec')")


class AttachTargetKind(str, Enum):
    """Network hop targeted by a direct interactive attach ticket (`worker` or `edge`)."""

    WORKER = "worker"
    EDGE = "edge"

    @classmethod
    def coerce(cls, value: str | AttachTargetKind) -> AttachTargetKind:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid attach target kind {value!r} (expected 'worker' or 'edge')")
        for member in cls:
            if member.value == value:
                return member
        raise ValueError(f"invalid attach target kind {value!r} (expected 'worker' or 'edge')")


@dataclass(frozen=True)
class AttachTicket:
    """Direct interactive attach ticket returned by `POST /v1/sandboxes/<id>/attach-ticket`."""

    ticket: str
    target_addr: str
    target_kind: AttachTargetKind
    session_id: str
    expires_at_unix_ms: int
    fallback_attach_url: str

    def __repr__(self) -> str:
        return (
            f"AttachTicket(ticket='[REDACTED]', target_addr={self.target_addr!r}, "
            f"target_kind={self.target_kind!r}, session_id={self.session_id!r}, "
            f"expires_at_unix_ms={self.expires_at_unix_ms!r}, "
            f"fallback_attach_url={self.fallback_attach_url!r})"
        )

    def validate(self) -> None:
        if not isinstance(self.ticket, str) or not _is_ascii_graphic(self.ticket):
            raise ValueError("attach ticket must be non-empty ASCII graphic")
        if not isinstance(self.target_addr, str) or not _is_ascii_graphic(self.target_addr):
            raise ValueError("target_addr must be non-empty ASCII graphic")
        if not isinstance(self.session_id, str) or not _HEX32_RE.match(self.session_id):
            raise ValueError("session_id must be a 32-character hex string")
        if not isinstance(self.fallback_attach_url, str) or not self.fallback_attach_url.startswith(
            SANDBOXES_PATH_PREFIX
        ):
            raise ValueError(f"fallback_attach_url must start with {SANDBOXES_PATH_PREFIX!r}")

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> AttachTicket:
        ticket = data.get("ticket")
        target_addr = data.get("target_addr")
        target_kind_raw = data.get("target_kind")
        session_id = data.get("session_id")
        expires_at = data.get("expires_at_unix_ms")
        fallback = data.get("fallback_attach_url")

        if not isinstance(ticket, str):
            raise ValueError("missing or invalid 'ticket'")
        if not isinstance(target_addr, str):
            raise ValueError("missing or invalid 'target_addr'")
        target_kind = AttachTargetKind.coerce(target_kind_raw)  # type: ignore[arg-type]
        if not isinstance(session_id, str):
            raise ValueError("missing or invalid 'session_id'")
        if isinstance(expires_at, bool) or not isinstance(expires_at, int) or expires_at < 0:
            raise ValueError("missing or invalid 'expires_at_unix_ms'")
        if not isinstance(fallback, str):
            raise ValueError("missing or invalid 'fallback_attach_url'")

        out = cls(
            ticket=ticket,
            target_addr=target_addr,
            target_kind=target_kind,
            session_id=session_id,
            expires_at_unix_ms=expires_at,
            fallback_attach_url=fallback,
        )
        out.validate()
        return out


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
    runtime: JobRuntime | None = None
    worker_id: str | None = None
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
    batch_start_deadline_unix_ms: int | None = None
    region: str | None = None
    placed_region: str | None = None
    last_snapshot: str | None = None
    idle_timeout_ms: int | None = None
    auto_pause: bool | None = None
    auto_resume: bool | None = None

    @property
    def id(self) -> str:
        """The job identifier in its text form (`job-` and 16 characters)."""
        return self.job_id

    @property
    def is_exited(self) -> bool:
        return self.exit is not None or self.state.lower() in (
            "exited",
            "terminated",
            "stopped",
            "failed",
        )

    @property
    def is_region_blackout(self) -> bool:
        return self.state.lower() == "region_blackout"

    @property
    def is_missing(self) -> bool:
        return self.state.lower() == "missing"

    @property
    def is_unavailable(self) -> bool:
        return self.is_region_blackout or self.is_missing

    @property
    def is_terminal(self) -> bool:
        return self.is_exited or self.is_missing

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> SandboxInfo:
        raw_id = _opt_str(data, "job_id")
        if not raw_id:
            raise ValueError("sandbox response missing 'job_id'")
        job_id = validate_job_id(raw_id)
        state = _opt_str(data, "state") or "unknown"

        raw_runtime = data.get("runtime")
        if raw_runtime is None:
            runtime = None
        elif not isinstance(raw_runtime, str):
            raise ValueError(f"invalid runtime {raw_runtime!r} (expected string)")
        else:
            runtime = JobRuntime.coerce(raw_runtime)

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

        raw_last_snapshot = data.get("last_snapshot_id")
        if raw_last_snapshot is None:
            last_snapshot: str | None = None
        elif not isinstance(raw_last_snapshot, str):
            raise ValueError(
                f"invalid last_snapshot_id {raw_last_snapshot!r} (expected snap-* string)"
            )
        elif not raw_last_snapshot.strip():
            last_snapshot = None
        else:
            trimmed_snap = raw_last_snapshot.strip()
            if trimmed_snap.startswith(ID_PREFIX_SNAP):
                last_snapshot = validate_snapshot_id(trimmed_snap, "last_snapshot_id")
            elif len(trimmed_snap) == 64:
                # Bridge for untouched rpc.py::_info_from_record until #3085 merges.
                last_snapshot = validate_digest(trimmed_snap, "last_snapshot_id")
            else:
                last_snapshot = validate_snapshot_id(trimmed_snap, "last_snapshot_id")

        return cls(
            job_id=job_id,
            state=state,
            runtime=runtime,
            worker_id=_opt_worker_id(data, "worker_id"),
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
            batch_start_deadline_unix_ms=_opt_int(data, "batch_start_deadline_unix_ms"),
            region=_opt_str(data, "region"),
            placed_region=_opt_str(data, "placed_region"),
            last_snapshot=last_snapshot,
            idle_timeout_ms=_opt_int(data, "idle_timeout_ms"),
            auto_pause=_opt_bool(data, "auto_pause"),
            auto_resume=_opt_bool(data, "auto_resume"),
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
        if self.runtime is not None:
            out["runtime"] = self.runtime.value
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
        if self.batch_start_deadline_unix_ms is not None:
            out["batch_start_deadline_unix_ms"] = self.batch_start_deadline_unix_ms
        if self.placed_region is not None:
            out["placed_region"] = self.placed_region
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
        if self.region is not None:
            out["region"] = self.region
        if self.last_snapshot is not None:
            out["last_snapshot_id"] = self.last_snapshot
        if self.exit is not None:
            out["exit"] = self.exit.to_dict()
        if self.idle_timeout_ms is not None:
            out["idle_timeout_ms"] = self.idle_timeout_ms
        if self.auto_pause is not None:
            out["auto_pause"] = self.auto_pause
        if self.auto_resume is not None:
            out["auto_resume"] = self.auto_resume
        return out


@dataclass(frozen=True)
class WorkerInfo:
    """Worker status returned by `GET /v1/workers`."""

    worker_id: str
    state: str
    endpoint: str | None = None
    arch: str | None = None
    reclaimable: bool | None = None
    draining: bool | None = None
    region_id: str | None = None
    az_id: str | None = None
    vpc_id: str | None = None
    cpus: int | None = None
    mem_mb: int | None = None
    cpu_millis_total: int | None = None
    cpu_millis_available: int | None = None
    memory_mib_total: int | None = None
    memory_mib_available: int | None = None
    active_jobs: int | None = None
    capacity: int | None = None
    lease_term: int | None = None
    identity: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> WorkerInfo:
        wid = _opt_worker_id(data, "worker_id", "id")
        if wid is None:
            raise ValueError("worker response missing 'worker_id'")
        return cls(
            worker_id=wid,
            state=_opt_str(data, "state") or "unknown",
            endpoint=_opt_str(data, "endpoint", "addr", "listen_addr"),
            arch=_opt_str(data, "arch"),
            reclaimable=_opt_bool(data, "reclaimable"),
            draining=_opt_bool(data, "draining"),
            region_id=_opt_str(data, "region_id") or None,
            az_id=_opt_str(data, "az_id") or None,
            vpc_id=_opt_str(data, "vpc_id") or None,
            cpus=_opt_int(data, "cpus"),
            mem_mb=_opt_int(data, "mem_mb"),
            cpu_millis_total=_opt_int(data, "cpu_millis_total", "cpu_millis"),
            cpu_millis_available=_opt_int(data, "cpu_millis_available"),
            memory_mib_total=_opt_int(data, "memory_mib_total", "memory_mib"),
            memory_mib_available=_opt_int(data, "memory_mib_available"),
            active_jobs=_opt_int(data, "active_jobs"),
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
        raw_id = _opt_str(data, "job_id") or fallback_job_id
        if not raw_id:
            raise ValueError("terminate response missing 'job_id'")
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


# Mirrored from `crates/rvisor-protocol/src/exec.rs`.
DEFAULT_EXEC_TIMEOUT_MS = 60_000
MAX_EXEC_TIMEOUT_MS = 3_600_000


@dataclass(frozen=True)
class ExecResult:
    """Result of executing a command inside a sandbox (`POST /v1/sandboxes/<id>/exec`)."""

    exit_code: int
    stdout: str = ""
    stderr: str = ""
    snapshot_id: str | None = None
    timeout_ms: int | None = None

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
        raw_timeout = data.get("timeout_ms")
        timeout_ms = (
            raw_timeout
            if isinstance(raw_timeout, int) and not isinstance(raw_timeout, bool) and raw_timeout >= 0
            else None
        )
        return cls(
            exit_code=int(raw_code),
            stdout="" if raw_stdout is None else str(raw_stdout),
            stderr="" if raw_stderr is None else str(raw_stderr),
            snapshot_id=_opt_str(data, "snapshot_id"),
            timeout_ms=timeout_ms,
        )


@dataclass(frozen=True)
class Snapshot:
    """Snapshot descriptor returned by `POST /v1/sandboxes/<id>/snapshot`."""

    snapshot_id: str
    source_job_id: str | None = None
    mode: SnapshotMode | None = None
    manifest_digest: str | None = None
    captured_parts: int | None = None
    metadata: dict[str, Any] = field(default_factory=dict)

    @property
    def id(self) -> str:
        return self.snapshot_id

    @property
    def job_id(self) -> str | None:
        return self.source_job_id

    @classmethod
    def from_dict(
        cls,
        data: Mapping[str, Any],
        *,
        source_job_id: str | None = None,
        mode: SnapshotMode | None = None,
    ) -> Snapshot:
        raw_snap_id = _opt_str(data, "snapshot_id")
        if not raw_snap_id:
            raise ValueError("snapshot response missing 'snapshot_id'")
        snap_id = validate_snapshot_id(raw_snap_id, "snapshot_id")
        resolved_job_id = source_job_id or _opt_str(data, "job_id", "source_job_id")
        resolved_mode = mode
        if resolved_mode is None:
            raw_mode = _opt_str(data, "mode")
            if raw_mode:
                resolved_mode = SnapshotMode.coerce(raw_mode)
        return cls(
            snapshot_id=snap_id,
            source_job_id=resolved_job_id,
            mode=resolved_mode,
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "snapshot_id": self.snapshot_id,
        }
        if self.source_job_id is not None:
            out["job_id"] = self.source_job_id
        if self.mode is not None:
            out["mode"] = self.mode.value
        return out


@dataclass(frozen=True)
class DeletedResponse:
    """Uniform response from `DELETE /v1/sandboxes/<id>` and `DELETE /v1/snapshots/<snap_id>`."""

    deleted: bool
    id: str

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DeletedResponse:
        deleted = data.get("deleted")
        if not isinstance(deleted, bool):
            raise ValueError("delete response missing boolean 'deleted'")
        raw_id = _opt_str(data, "id")
        if not raw_id:
            raise ValueError("delete response missing 'id'")
        return cls(deleted=deleted, id=raw_id)

    def to_dict(self) -> dict[str, Any]:
        return {
            "deleted": self.deleted,
            "id": self.id,
        }


@dataclass(frozen=True)
class SandboxesSummary:
    """Summary counters from `GET /v1/sandboxes`."""

    total: int
    pending: int
    placed: int
    running: int
    stopped: int = 0
    exited: int = 0
    region_blackout: int = 0
    missing: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> SandboxesSummary:
        return cls(
            total=_opt_int(data, "total") or 0,
            pending=_opt_int(data, "pending") or 0,
            placed=_opt_int(data, "placed") or 0,
            running=_opt_int(data, "running") or 0,
            stopped=_opt_int(data, "stopped") or 0,
            exited=_opt_int(data, "exited") or 0,
            region_blackout=_opt_int(data, "region_blackout") or 0,
            missing=_opt_int(data, "missing") or 0,
        )


@dataclass(frozen=True)
class SandboxList:
    """Paginated/cursor response from `GET /v1/sandboxes`.

    Behaves as a sequence of `SandboxInfo` (`iter`, `len`, indexing) while exposing
    `sandboxes`, `next_cursor`, `watermark`, and `summary`.
    """

    sandboxes: tuple[SandboxInfo, ...]
    next_cursor: str | None = None
    watermark: int | None = None
    summary: SandboxesSummary | None = None

    def __iter__(self) -> Any:
        return iter(self.sandboxes)

    def __len__(self) -> int:
        return len(self.sandboxes)

    def __getitem__(self, index: Any) -> Any:
        return self.sandboxes[index]

    def __bool__(self) -> bool:
        return bool(self.sandboxes)

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> SandboxList:
        raw_items = data.get("sandboxes")
        if not isinstance(raw_items, list):
            raise ValueError("sandboxes response missing 'sandboxes' array")
        raw_summary = data.get("summary")
        summary = (
            SandboxesSummary.from_dict(raw_summary)
            if isinstance(raw_summary, Mapping)
            else None
        )
        return cls(
            sandboxes=tuple(SandboxInfo.from_dict(item) for item in raw_items),
            next_cursor=_opt_str(data, "next_cursor"),
            watermark=_opt_int(data, "watermark"),
            summary=summary,
        )


@dataclass(frozen=True)
class TierQuotaConfig:
    """Configured limits for one job tier (`on-demand`, `spot`, or `batch`)."""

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
    """Snapshot of one tenant's configured and active quotas (`/internal/v1/tenants/<id>/quotas`)."""

    tenant_id: int
    name: str
    quota_mode: str
    enabled: bool
    shard_count: int
    home_shard: int | None
    on_demand: TierQuotaUsage
    spot: TierQuotaUsage
    batch: TierQuotaUsage | None = None
    workspace_id: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TenantQuotaSnapshot:
        tid = _opt_int(data, "tenant_id")
        if tid is None:
            raise ValueError("quota snapshot missing 'tenant_id'")
        raw_od = data.get("on_demand")
        raw_sp = data.get("spot")
        raw_ba = data.get("batch")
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
            batch=(
                TierQuotaUsage.from_dict(raw_ba)
                if isinstance(raw_ba, Mapping)
                else None
            ),
            workspace_id=_opt_str(data, "workspace_id"),
        )


@dataclass(frozen=True)
class PublicTierQuotaUsage:
    """Public quota configuration and active usage for one tier (`GET /v1/quotas`)."""

    configured: TierQuotaConfig
    active_jobs: int
    active_memory_mib: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> PublicTierQuotaUsage:
        raw_cfg = data.get("configured")
        cfg = (
            TierQuotaConfig.from_dict(raw_cfg)
            if isinstance(raw_cfg, Mapping)
            else TierQuotaConfig(0, 0, 0, 0)
        )
        return cls(
            configured=cfg,
            active_jobs=_opt_int(data, "active_jobs") or 0,
            active_memory_mib=_opt_int(data, "active_memory_mib") or 0,
        )


@dataclass(frozen=True)
class PublicQuotaSnapshot:
    """Public workspace quota view returned by `GET /v1/quotas`."""

    workspace_id: str
    name: str
    enabled: bool
    on_demand: PublicTierQuotaUsage
    spot: PublicTierQuotaUsage
    batch: PublicTierQuotaUsage

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> PublicQuotaSnapshot:
        ws_id = _opt_str(data, "workspace_id")
        if not ws_id:
            raise ValueError("public quota snapshot missing 'workspace_id'")
        raw_od = data.get("on_demand")
        raw_sp = data.get("spot")
        raw_ba = data.get("batch")
        enabled_opt = _opt_bool(data, "enabled")
        return cls(
            workspace_id=ws_id,
            name=_opt_str(data, "name") or "default",
            enabled=True if enabled_opt is None else enabled_opt,
            on_demand=(
                PublicTierQuotaUsage.from_dict(raw_od)
                if isinstance(raw_od, Mapping)
                else PublicTierQuotaUsage(TierQuotaConfig(0, 0, 0, 0), 0, 0)
            ),
            spot=(
                PublicTierQuotaUsage.from_dict(raw_sp)
                if isinstance(raw_sp, Mapping)
                else PublicTierQuotaUsage(TierQuotaConfig(0, 0, 0, 0), 0, 0)
            ),
            batch=(
                PublicTierQuotaUsage.from_dict(raw_ba)
                if isinstance(raw_ba, Mapping)
                else PublicTierQuotaUsage(TierQuotaConfig(0, 0, 0, 0), 0, 0)
            ),
        )


def validate_path_segment(value: str, field_name: str = "segment") -> str:
    """Validate a single URL path/query segment against empty values and injection characters."""
    if not isinstance(value, str):
        raise ValueError(f"{field_name} must be a str, got {type(value).__name__}")
    trimmed = value.strip()
    if not trimmed:
        raise ValueError(f"{field_name} must not be empty")
    if trimmed in (".", ".."):
        raise ValueError(f"{field_name} must not be '.' or '..'")
    for ch in trimmed:
        code = ord(ch)
        if code <= 0x20 or code >= 0x7F or ch in "/\\?#%&":
            raise ValueError(f"{field_name} contains forbidden URL character: {trimmed!r}")
    return trimmed


@dataclass(frozen=True)
class AliasBinding:
    """Tenant-scoped sandbox alias binding from `/v1/aliases`."""

    alias: str
    tenant_id: int
    network_id: int
    job_id: str
    updated_at_unix_ms: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> AliasBinding:
        alias = _opt_str(data, "alias")
        jid = _opt_str(data, "job_id")
        if not alias or not jid:
            raise ValueError("alias binding missing 'alias' or 'job_id'")
        tid = _opt_int(data, "tenant_id")
        nid = _opt_int(data, "network_id")
        return cls(
            alias=alias,
            tenant_id=1 if tid is None else tid,
            network_id=(1 if tid is None else tid) if nid is None else nid,
            job_id=validate_job_id(jid),
            updated_at_unix_ms=_opt_int(data, "updated_at_unix_ms") or 0,
        )


@dataclass(frozen=True)
class AliasListResponse:
    """Response from `GET /v1/aliases`."""

    tenant_id: int
    aliases: tuple[AliasBinding, ...]

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> AliasListResponse:
        raw_items = data.get("aliases")
        if not isinstance(raw_items, list):
            raise ValueError("alias list response missing 'aliases' array")
        tid = _opt_int(data, "tenant_id")
        return cls(
            tenant_id=1 if tid is None else tid,
            aliases=tuple(AliasBinding.from_dict(item) for item in raw_items),
        )


@dataclass(frozen=True)
class DeleteAliasResponse:
    """Response from `DELETE /v1/aliases/<alias>`."""

    deleted: bool
    id: str

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DeleteAliasResponse:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for delete alias response")
        return cls(
            deleted=_strict_bool(data, "deleted"),
            id=_strict_str(data, "id", non_empty=True),
        )

    def to_dict(self) -> dict[str, Any]:
        return {"deleted": self.deleted, "id": self.id}


@dataclass(frozen=True)
class ApiKeyMetadata:
    """Non-secret API key metadata from `/v1/tenants/<id>/keys`."""

    key_id: str
    tenant_id: int
    label: str
    revoked: bool = False
    created_at_unix_ms: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ApiKeyMetadata:
        kid = _opt_str(data, "key_id")
        if not kid:
            raise ValueError("API key metadata missing 'key_id'")
        return cls(
            key_id=kid,
            tenant_id=_opt_int(data, "tenant_id") or 0,
            label=_opt_str(data, "label") or "default",
            revoked=bool(_opt_bool(data, "revoked")),
            created_at_unix_ms=_opt_int(data, "created_at_unix_ms") or 0,
        )


@dataclass(frozen=True)
class IssuedApiKey:
    """Newly issued API key from `POST /v1/tenants/<id>/keys`."""

    key_id: str
    tenant_id: int
    label: str
    api_key: str
    created_at_unix_ms: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> IssuedApiKey:
        kid = _opt_str(data, "key_id")
        key = _opt_str(data, "api_key")
        if not kid or not key:
            raise ValueError("issued API key missing 'key_id' or 'api_key'")
        return cls(
            key_id=kid,
            tenant_id=_opt_int(data, "tenant_id") or 0,
            label=_opt_str(data, "label") or "default",
            api_key=key,
            created_at_unix_ms=_opt_int(data, "created_at_unix_ms") or 0,
        )


@dataclass(frozen=True)
class TenantRecord:
    """Tenant record returned by `/v1/tenants` and `/v1/tenants/<id>`."""

    tenant_id: int
    name: str
    quota_mode: str
    enabled: bool
    on_demand: TierQuotaConfig
    spot: TierQuotaConfig
    created_at_unix_ms: int = 0
    key_id: str | None = None
    api_key: str | None = None
    keys: tuple[ApiKeyMetadata, ...] = ()

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TenantRecord:
        tid = _opt_int(data, "tenant_id")
        if tid is None:
            raise ValueError("tenant record missing 'tenant_id'")
        raw_od = data.get("on_demand")
        raw_sp = data.get("spot")
        enabled_opt = _opt_bool(data, "enabled")
        raw_keys = data.get("keys")
        keys = (
            tuple(ApiKeyMetadata.from_dict(k) for k in raw_keys)
            if isinstance(raw_keys, list)
            else ()
        )
        return cls(
            tenant_id=tid,
            name=_opt_str(data, "name") or "default",
            quota_mode=_opt_str(data, "quota_mode") or "home_shard",
            enabled=True if enabled_opt is None else enabled_opt,
            on_demand=(
                TierQuotaConfig.from_dict(raw_od)
                if isinstance(raw_od, Mapping)
                else TierQuotaConfig(0, 0, 0, 0)
            ),
            spot=(
                TierQuotaConfig.from_dict(raw_sp)
                if isinstance(raw_sp, Mapping)
                else TierQuotaConfig(0, 0, 0, 0)
            ),
            created_at_unix_ms=_opt_int(data, "created_at_unix_ms") or 0,
            key_id=_opt_str(data, "key_id"),
            api_key=_opt_str(data, "api_key"),
            keys=keys,
        )


class ServiceAuthMode(str, Enum):
    """Authentication mode for an ingress target (`public` or `token`)."""

    PUBLIC = "public"
    TOKEN = "token"

    @classmethod
    def coerce(cls, value: str | ServiceAuthMode) -> ServiceAuthMode:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(
                f"invalid ServiceAuthMode {value!r} (expected 'public' or 'token')"
            )
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid ServiceAuthMode {value!r} (expected 'public' or 'token')"
        )


@dataclass(frozen=True)
class IngressRouteRecord:
    """Ingress route record returned by `POST /v1/ingress/routes`."""

    hostname: str
    tenant_id: int
    domain_kind: str
    exposure_mode: str
    target_kind: str
    job_id: str | None
    service_id: str | None
    port: int | None
    tls_mode: str | None
    cert_id: str | None
    updated_at_unix_ms: int = 0
    auth: ServiceAuthMode | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> IngressRouteRecord:
        host = _opt_str(data, "hostname")
        if not host:
            raise ValueError("ingress route missing 'hostname'")
        tid = _opt_int(data, "tenant_id")
        tenant_id = 1 if tid is None else tid
        raw_target = data.get("target")
        target = raw_target if isinstance(raw_target, Mapping) else {}
        raw_jid = _opt_str(target, "job_id")
        raw_auth = _opt_str(target, "auth")
        raw_cid = _opt_str(data, "cert_id")
        return cls(
            hostname=host,
            tenant_id=tenant_id,
            domain_kind=_opt_str(data, "domain_kind") or "platform_wildcard",
            exposure_mode=_opt_str(data, "exposure_mode") or "shared_proxy",
            target_kind=_opt_str(target, "kind") or "single_job",
            job_id=validate_job_id(raw_jid) if raw_jid else None,
            service_id=_opt_str(target, "service_id"),
            port=_opt_int(target, "port"),
            tls_mode=_opt_str(target, "tls_mode"),
            cert_id=validate_cert_id(raw_cid) if raw_cid else None,
            updated_at_unix_ms=_opt_int(data, "updated_at_unix_ms") or 0,
            auth=ServiceAuthMode.coerce(raw_auth) if raw_auth else None,
        )


@dataclass(frozen=True)
class DeleteIngressRouteResponse:
    """Response from `DELETE /v1/ingress/routes?host=<hostname>`."""

    deleted: bool
    id: str

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DeleteIngressRouteResponse:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for delete ingress route response")
        return cls(
            deleted=_strict_bool(data, "deleted"),
            id=_strict_str(data, "id", non_empty=True),
        )

    def to_dict(self) -> dict[str, Any]:
        return {"deleted": self.deleted, "id": self.id}


@dataclass(frozen=True)
class IngressLookupResponse:
    """Resolution record from `GET /internal/v1/ingress/lookup?host=<hostname>`."""

    routable: bool
    hostname: str
    directory_version: int = 0
    tenant_id: int | None = None
    domain_kind: str | None = None
    exposure_mode: str | None = None
    target_kind: str | None = None
    job_id: str | None = None
    port: int | None = None
    cert_id: str | None = None
    ownership_state: str | None = None
    service_id: str | None = None
    auth: ServiceAuthMode | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> IngressLookupResponse:
        raw_target = data.get("target")
        target = raw_target if isinstance(raw_target, Mapping) else {}
        raw_jid = _opt_str(target, "job_id")
        raw_auth = _opt_str(target, "auth")
        raw_cid = _opt_str(data, "cert_id")
        return cls(
            routable=bool(_opt_bool(data, "routable")),
            hostname=_opt_str(data, "hostname") or "",
            directory_version=_opt_int(data, "directory_version") or 0,
            tenant_id=_opt_int(data, "tenant_id"),
            domain_kind=_opt_str(data, "domain_kind"),
            exposure_mode=_opt_str(data, "exposure_mode"),
            target_kind=_opt_str(target, "kind"),
            job_id=validate_job_id(raw_jid) if raw_jid else None,
            port=_opt_int(target, "port"),
            cert_id=validate_cert_id(raw_cid) if raw_cid else None,
            ownership_state=_opt_str(data, "ownership_state"),
            service_id=_opt_str(target, "service_id"),
            auth=ServiceAuthMode.coerce(raw_auth) if raw_auth else None,
        )


@dataclass(frozen=True)
class CustomDomainRecord:
    """Custom domain ownership record from `/v1/ingress/domains*`."""

    hostname: str
    tenant_id: int
    ownership_state: str
    txt_token: str | None
    owner_since_unix_ms: int | None
    updated_at_unix_ms: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> CustomDomainRecord:
        host = _opt_str(data, "hostname")
        if not host:
            raise ValueError("custom domain record missing 'hostname'")
        tid = _opt_int(data, "tenant_id")
        return cls(
            hostname=host,
            tenant_id=1 if tid is None else tid,
            ownership_state=_opt_str(data, "ownership_state") or "pending_ownership",
            txt_token=_opt_str(data, "txt_token"),
            owner_since_unix_ms=_opt_int(data, "owner_since_unix_ms"),
            updated_at_unix_ms=_opt_int(data, "updated_at_unix_ms") or 0,
        )


@dataclass(frozen=True)
class ServiceTokenMetadata:
    """Non-secret metadata for a service or workspace bearer token."""

    token_id: str
    tenant_id: int
    scope: str
    label: str = ""
    created_at_unix_ms: int = 0
    service_id: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ServiceTokenMetadata:
        token_id = _opt_str(data, "token_id")
        if not token_id:
            raise ValueError("service token metadata missing 'token_id'")
        tid = _opt_int(data, "tenant_id")
        if tid is None:
            raise ValueError("service token metadata missing 'tenant_id'")
        scope = _opt_str(data, "scope")
        if scope not in ("workspace", "service"):
            raise ValueError(f"invalid service token scope {scope!r}")
        service_id = _opt_str(data, "service_id")
        if scope == "service" and not service_id:
            raise ValueError("service-scoped token metadata missing 'service_id'")
        return cls(
            token_id=token_id,
            tenant_id=tid,
            scope=scope,
            label=_opt_str(data, "label") or "",
            created_at_unix_ms=_opt_int(data, "created_at_unix_ms") or 0,
            service_id=service_id if scope == "service" else None,
        )


@dataclass(frozen=True)
class IssuedServiceToken:
    """Newly issued service bearer token; plaintext `token` is redacted in `repr()`."""

    metadata: ServiceTokenMetadata
    token: str

    @property
    def token_id(self) -> str:
        return self.metadata.token_id

    @property
    def tenant_id(self) -> int:
        return self.metadata.tenant_id

    @property
    def scope(self) -> str:
        return self.metadata.scope

    @property
    def service_id(self) -> str | None:
        return self.metadata.service_id

    @property
    def label(self) -> str:
        return self.metadata.label

    @property
    def created_at_unix_ms(self) -> int:
        return self.metadata.created_at_unix_ms

    def __repr__(self) -> str:
        return f"IssuedServiceToken(metadata={self.metadata!r}, token='[REDACTED]')"

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> IssuedServiceToken:
        metadata = ServiceTokenMetadata.from_dict(data)
        token = _opt_str(data, "token")
        if not token:
            raise ValueError("issued service token missing 'token'")
        return cls(metadata=metadata, token=token)


@dataclass(frozen=True)
class ServiceTokenList:
    """Response from `GET /v1/services/<service_id>/tokens` or `GET /v1/service-tokens`."""

    tenant_id: int
    tokens: tuple[ServiceTokenMetadata, ...]

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ServiceTokenList:
        tid = _opt_int(data, "tenant_id")
        if tid is None:
            raise ValueError("service token list missing 'tenant_id'")
        raw_items = data.get("tokens")
        if not isinstance(raw_items, list):
            raise ValueError("service token list missing 'tokens' array")
        return cls(
            tenant_id=tid,
            tokens=tuple(ServiceTokenMetadata.from_dict(item) for item in raw_items),
        )


@dataclass(frozen=True)
class RevokedServiceToken:
    """Response from `DELETE /v1/services/<id>/tokens/<tid>` or `/v1/service-tokens/<tid>`."""

    deleted: bool
    id: str

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> RevokedServiceToken:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for revoked service token response")
        return cls(
            deleted=_strict_bool(data, "deleted"),
            id=_strict_str(data, "id", non_empty=True),
        )

    def to_dict(self) -> dict[str, Any]:
        return {"deleted": self.deleted, "id": self.id}


def validate_ingress_segment(value: str, field_name: str = "segment") -> str:
    """Strictly validate an ingress URL path segment (hostname or ACME token).

    Rejects empty strings, leading/trailing/embedded whitespace, control
    characters, path separators, query/fragment delimiters, and `..` traversal.
    """
    if not isinstance(value, str):
        raise ValueError(f"{field_name} must be a str, got {type(value).__name__}")
    if not value:
        raise ValueError(f"{field_name} must not be empty")
    if value in (".", "..") or ".." in value:
        raise ValueError(f"{field_name} must not contain '.' or '..' path traversal")
    for ch in value:
        code = ord(ch)
        if code <= 0x20 or code >= 0x7F or ch in "/\\?#%&":
            raise ValueError(
                f"{field_name} contains forbidden URL, whitespace, or control characters"
            )
    return value


@dataclass(frozen=True)
class AcmeChallenge:
    """ACME HTTP-01 challenge record from `PUT` / `GET /v1/ingress/acme/<host>/<token>`."""

    hostname: str
    token: str
    key_authorization: str
    directory_version: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> AcmeChallenge:
        host = _opt_str(data, "hostname")
        token = _opt_str(data, "token")
        key_auth = _opt_str(data, "key_authorization")
        if not host or not token or not key_auth:
            raise ValueError(
                "ACME challenge record missing 'hostname', 'token', or 'key_authorization'"
            )
        return cls(
            hostname=host,
            token=token,
            key_authorization=key_auth,
            directory_version=_opt_int(data, "directory_version") or 0,
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "hostname": self.hostname,
            "token": self.token,
            "key_authorization": self.key_authorization,
            "directory_version": self.directory_version,
        }


@dataclass(frozen=True)
class StoreCertificateRequest:
    """Request payload for `POST /v1/ingress/certs` with redacted `private_key` in `repr()`."""

    cert_chain_pem: str
    private_key: str
    hostname: str | None = None
    is_wildcard: bool = False
    tenant_id: int | None = None
    expires_at_unix_ms: int | None = None

    def __repr__(self) -> str:
        return (
            f"StoreCertificateRequest(cert_chain_pem={self.cert_chain_pem!r}, "
            f"private_key='<redacted>', "
            f"hostname={self.hostname!r}, "
            f"is_wildcard={self.is_wildcard!r}, "
            f"tenant_id={self.tenant_id!r}, "
            f"expires_at_unix_ms={self.expires_at_unix_ms!r})"
        )


@dataclass(frozen=True)
class CertificateMetadata:
    """Non-secret metadata for a stored ingress TLS certificate (server-assigned `cert-*` ID)."""

    tenant_id: int
    cert_id: str
    hostname: str | None
    is_wildcard: bool
    cert_chain_pem: str
    created_at_unix_ms: int = 0
    expires_at_unix_ms: int | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> CertificateMetadata:
        tid = _opt_int(data, "tenant_id")
        raw_cid = _opt_str(data, "cert_id")
        pem = _opt_str(data, "cert_chain_pem")
        if tid is None or not raw_cid or pem is None:
            raise ValueError(
                "certificate metadata missing 'tenant_id', 'cert_id', or 'cert_chain_pem'"
            )
        return cls(
            tenant_id=tid,
            cert_id=validate_cert_id(raw_cid),
            hostname=_opt_str(data, "hostname"),
            is_wildcard=bool(_opt_bool(data, "is_wildcard")),
            cert_chain_pem=pem,
            created_at_unix_ms=_opt_int(data, "created_at_unix_ms") or 0,
            expires_at_unix_ms=_opt_int(data, "expires_at_unix_ms"),
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "tenant_id": self.tenant_id,
            "cert_id": self.cert_id,
            "is_wildcard": self.is_wildcard,
            "cert_chain_pem": self.cert_chain_pem,
            "created_at_unix_ms": self.created_at_unix_ms,
        }
        if self.hostname is not None:
            out["hostname"] = self.hostname
        if self.expires_at_unix_ms is not None:
            out["expires_at_unix_ms"] = self.expires_at_unix_ms
        return out


@dataclass(frozen=True)
class CertificateList:
    """Response from `GET /v1/ingress/certs`."""

    tenant_id: int
    certificates: tuple[CertificateMetadata, ...]

    @classmethod
    def from_dict(
        cls,
        data: Mapping[str, Any],
        *,
        default_tenant_id: int = 1,
    ) -> CertificateList:
        raw_items = data.get("certificates")
        if not isinstance(raw_items, list):
            raise ValueError("certificate list response missing 'certificates' array")
        tid = _opt_int(data, "tenant_id")
        return cls(
            tenant_id=default_tenant_id if tid is None else tid,
            certificates=tuple(CertificateMetadata.from_dict(item) for item in raw_items),
        )


# ---------------------------------------------------------------------------
# Function Pools (`/v1/functions*`, `/internal/v1/functions`)
# ---------------------------------------------------------------------------

MAX_FUNCTION_NAME_LEN = 63
MAX_SCALE_WINDOW_MS = 3_600_000
MAX_TRIGGER_NAME_LEN = 63
MAX_CRON_EXPR_LEN = 256
MAX_CRON_TARGET_LEN = 512

_DNS_LABEL_RE = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\Z")


def validate_function_name(name: str) -> str:
    """Validate a function pool name: 1..=63 ASCII `[a-z0-9-]`, starting and ending with `[a-z0-9]`."""
    if not isinstance(name, str) or not _DNS_LABEL_RE.match(name):
        raise ValueError(
            "function name must be 1..=63 ASCII `[a-z0-9-]` starting and ending with `[a-z0-9]`"
        )
    return name


def validate_cron_trigger_name(name: str) -> str:
    """Validate a cron trigger name: 1..=63 ASCII `[a-z0-9-]`, starting and ending with `[a-z0-9]`."""
    if not isinstance(name, str) or not _DNS_LABEL_RE.match(name):
        raise ValueError(
            "cron trigger name must be 1..=63 ASCII `[a-z0-9-]` starting and ending with `[a-z0-9]`"
        )
    return name


def _strict_u64(data: Mapping[str, Any], key: str, *, non_zero: bool = False) -> int:
    val = data.get(key)
    if isinstance(val, bool) or not isinstance(val, int) or val < 0 or val > _U64_MAX:
        raise ValueError(f"missing or invalid integer field {key!r}")
    if non_zero and val == 0:
        raise ValueError(f"field {key!r} must be >= 1")
    return val


def _strict_opt_u64(data: Mapping[str, Any], key: str, *, non_zero: bool = False) -> int | None:
    if key not in data or data[key] is None:
        return None
    return _strict_u64(data, key, non_zero=non_zero)


def _strict_u32(data: Mapping[str, Any], key: str, *, non_zero: bool = False) -> int:
    val = _strict_u64(data, key, non_zero=non_zero)
    if val > _U32_MAX:
        raise ValueError(f"field {key!r} value {val} exceeds u32 range")
    return val


def _strict_bool(data: Mapping[str, Any], key: str) -> bool:
    val = data.get(key)
    if not isinstance(val, bool):
        raise ValueError(f"missing or invalid boolean field {key!r}")
    return val


def _strict_opt_bool(data: Mapping[str, Any], key: str) -> bool | None:
    if key not in data or data[key] is None:
        return None
    return _strict_bool(data, key)


def _strict_str(data: Mapping[str, Any], key: str, *, non_empty: bool = False) -> str:
    val = data.get(key)
    if not isinstance(val, str):
        raise ValueError(f"missing or invalid string field {key!r}")
    if non_empty and not val:
        raise ValueError(f"field {key!r} must be non-empty")
    return val


def _strict_opt_str(data: Mapping[str, Any], key: str) -> str | None:
    if key not in data or data[key] is None:
        return None
    return _strict_str(data, key)


@dataclass(frozen=True)
class FunctionRevision:
    """Metadata for one retained revision of a function pool."""

    revision: int
    current: bool
    image: str | None = None
    created_at_unix_ms: int = 0

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FunctionRevision:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for function revision")
        return cls(
            revision=_strict_u64(data, "revision", non_zero=True),
            current=_strict_bool(data, "current"),
            image=_strict_opt_str(data, "image"),
            created_at_unix_ms=_strict_u64(data, "created_at_unix_ms"),
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "revision": self.revision,
            "created_at_unix_ms": self.created_at_unix_ms,
            "current": self.current,
        }
        if self.image is not None:
            out["image"] = self.image
        return out


@dataclass(frozen=True)
class FunctionQueueSample:
    """Last queue sample posted for a function revision."""

    queued: int
    in_flight: int
    oldest_queued_age_ms: int
    sampled_at_unix_ms: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FunctionQueueSample:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for function queue sample")
        return cls(
            queued=_strict_u64(data, "queued"),
            in_flight=_strict_u64(data, "in_flight"),
            oldest_queued_age_ms=_strict_u64(data, "oldest_queued_age_ms"),
            sampled_at_unix_ms=_strict_u64(data, "sampled_at_unix_ms"),
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "queued": self.queued,
            "in_flight": self.in_flight,
            "oldest_queued_age_ms": self.oldest_queued_age_ms,
            "sampled_at_unix_ms": self.sampled_at_unix_ms,
        }


@dataclass(frozen=True)
class FunctionRevisionStatus:
    """Per-revision replica counts and last queue sample from `GET /v1/functions/<name>/status`."""

    revision: int
    current: bool
    desired: int
    starting: int
    ready: int
    stopping: int
    sample: FunctionQueueSample | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FunctionRevisionStatus:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for function revision status")
        sample_keys = ("queued", "in_flight", "oldest_queued_age_ms", "sampled_at_unix_ms")
        present = [data.get(k) is not None for k in sample_keys]
        if any(present):
            if not all(present):
                raise ValueError("function revision status has partial queue sample fields")
            sample: FunctionQueueSample | None = FunctionQueueSample.from_dict(data)
        else:
            sample = None
        return cls(
            revision=_strict_u64(data, "revision", non_zero=True),
            current=_strict_bool(data, "current"),
            desired=_strict_u32(data, "desired"),
            starting=_strict_u32(data, "starting"),
            ready=_strict_u32(data, "ready"),
            stopping=_strict_u32(data, "stopping"),
            sample=sample,
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "revision": self.revision,
            "current": self.current,
            "desired": self.desired,
            "starting": self.starting,
            "ready": self.ready,
            "stopping": self.stopping,
        }
        if self.sample is not None:
            out.update(self.sample.to_dict())
        else:
            out["queued"] = None
            out["in_flight"] = None
            out["oldest_queued_age_ms"] = None
            out["sampled_at_unix_ms"] = None
        return out


@dataclass(frozen=True)
class FunctionStatus:
    """Response from `GET /v1/functions/<name>/status`."""

    name: str
    revisions: tuple[FunctionRevisionStatus, ...]

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FunctionStatus:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for function status")
        name = _strict_str(data, "name", non_empty=True)
        raw_revs = data.get("revisions")
        if not isinstance(raw_revs, list):
            raise ValueError("function status response missing 'revisions' array")
        return cls(
            name=name,
            revisions=tuple(FunctionRevisionStatus.from_dict(item) for item in raw_revs),
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "revisions": [rev.to_dict() for rev in self.revisions],
        }


@dataclass(frozen=True)
class RetireFunctionRevisionResponse:
    """Response from `DELETE /v1/functions/<name>/revisions/<revision>`."""

    deleted: bool
    name: str
    revision: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> RetireFunctionRevisionResponse:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for retire function revision response")
        return cls(
            deleted=_strict_bool(data, "deleted"),
            name=_strict_str(data, "name", non_empty=True),
            revision=_strict_u64(data, "revision", non_zero=True),
        )

    def to_dict(self) -> dict[str, Any]:
        return {"deleted": self.deleted, "name": self.name, "revision": self.revision}


@dataclass(frozen=True)
class ScaleFunctionResponse:
    """Response from `POST /internal/v1/functions/scale`."""

    revision: int
    desired: int
    starting: int
    ready: int
    stopping: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ScaleFunctionResponse:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for scale function response")
        return cls(
            revision=_strict_u64(data, "revision", non_zero=True),
            desired=_strict_u32(data, "desired"),
            starting=_strict_u32(data, "starting"),
            ready=_strict_u32(data, "ready"),
            stopping=_strict_u32(data, "stopping"),
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "revision": self.revision,
            "desired": self.desired,
            "starting": self.starting,
            "ready": self.ready,
            "stopping": self.stopping,
        }


@dataclass(frozen=True)
class FunctionPool:
    """Function pool record returned by `/v1/functions*` and `/internal/v1/functions`."""

    name: str
    tenant_id: int
    revision: int
    image: str | None
    vcpus: float
    ram_mib: int
    tier: JobTier
    runtime: JobRuntime
    target_concurrency: int
    max_concurrency: int
    min_replicas: int
    max_replicas: int
    buffer_replicas: int
    scaleup_window_ms: int
    scaledown_window_ms: int
    stale_after_ms: int
    id: str | None = None
    queue_age_target_ms: int | None = None
    max_queued: int | None = None
    created_at_unix_ms: int = 0
    updated_at_unix_ms: int = 0
    revisions: tuple[FunctionRevision, ...] | None = None
    current: bool | None = None
    # Internal-only fields populated on `/internal/v1/functions` rows:
    queue_object_id: int | None = None
    shape_class: int | None = None
    spec_digest: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FunctionPool:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for function pool")
        name = _strict_str(data, "name", non_empty=True)
        tenant_id = _strict_u64(data, "tenant_id")
        revision = _strict_u64(data, "revision", non_zero=True)
        image = _strict_opt_str(data, "image")
        fn_id = _strict_opt_str(data, "id")
        if "vcpus" in data and data["vcpus"] is not None:
            raw_vcpus = data["vcpus"]
            if isinstance(raw_vcpus, bool) or not isinstance(raw_vcpus, (int, float)) or not math.isfinite(float(raw_vcpus)) or float(raw_vcpus) <= 0:
                raise ValueError("function pool 'vcpus' must be a positive number")
            vcpus = float(raw_vcpus)
        elif "cpu_millis" in data and data["cpu_millis"] is not None:
            vcpus = _strict_u32(data, "cpu_millis") / 1000.0
        else:
            raise ValueError("function pool missing 'vcpus'")
        if "ram_mib" in data and data["ram_mib"] is not None:
            ram_mib = _strict_u32(data, "ram_mib")
        elif "memory_mib" in data and data["memory_mib"] is not None:
            ram_mib = _strict_u32(data, "memory_mib")
        else:
            raise ValueError("function pool missing 'ram_mib'")
        tier = JobTier.coerce(_strict_str(data, "tier"))
        runtime = JobRuntime.coerce(_strict_str(data, "runtime"))
        if runtime not in (JobRuntime.WARDEN, JobRuntime.BARE):
            raise ValueError(
                f"unknown function runtime {runtime.value!r} (expected 'warden' or 'bare')"
            )
        target_concurrency = _strict_u32(data, "target_concurrency")
        max_concurrency = _strict_u32(data, "max_concurrency", non_zero=True)
        min_replicas = _strict_u32(data, "min_replicas")
        max_replicas = _strict_u32(data, "max_replicas")
        buffer_replicas = _strict_u32(data, "buffer_replicas")
        scaleup_window_ms = _strict_u64(data, "scaleup_window_ms")
        scaledown_window_ms = _strict_u64(data, "scaledown_window_ms")
        stale_after_ms = _strict_u64(data, "stale_after_ms")
        queue_age_target_ms = _strict_opt_u64(data, "queue_age_target_ms")
        max_queued = _strict_opt_u64(data, "max_queued")
        created_at_unix_ms = _strict_u64(data, "created_at_unix_ms")
        updated_at_unix_ms = _strict_u64(data, "updated_at_unix_ms")
        revisions: tuple[FunctionRevision, ...] | None = None
        if data.get("revisions") is not None:
            raw_revs = data["revisions"]
            if not isinstance(raw_revs, list):
                raise ValueError("function pool 'revisions' must be an array")
            revisions = tuple(FunctionRevision.from_dict(item) for item in raw_revs)
        current = _strict_opt_bool(data, "current")
        queue_object_id = _strict_opt_u64(data, "queue_object_id")
        shape_class = _opt_int(data, "shape_class")
        spec_digest = _strict_opt_str(data, "spec_digest")
        return cls(
            id=fn_id,
            name=name,
            tenant_id=tenant_id,
            revision=revision,
            image=image,
            vcpus=vcpus,
            ram_mib=ram_mib,
            tier=tier,
            runtime=runtime,
            target_concurrency=target_concurrency,
            max_concurrency=max_concurrency,
            min_replicas=min_replicas,
            max_replicas=max_replicas,
            buffer_replicas=buffer_replicas,
            scaleup_window_ms=scaleup_window_ms,
            scaledown_window_ms=scaledown_window_ms,
            stale_after_ms=stale_after_ms,
            queue_age_target_ms=queue_age_target_ms,
            max_queued=max_queued,
            created_at_unix_ms=created_at_unix_ms,
            updated_at_unix_ms=updated_at_unix_ms,
            revisions=revisions,
            current=current,
            queue_object_id=queue_object_id,
            shape_class=shape_class,
            spec_digest=spec_digest,
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "name": self.name,
            "tenant_id": self.tenant_id,
            "revision": self.revision,
            "vcpus": self.vcpus,
            "ram_mib": self.ram_mib,
            "tier": self.tier.value,
            "runtime": self.runtime.value,
            "target_concurrency": self.target_concurrency,
            "max_concurrency": self.max_concurrency,
            "min_replicas": self.min_replicas,
            "max_replicas": self.max_replicas,
            "buffer_replicas": self.buffer_replicas,
            "scaleup_window_ms": self.scaleup_window_ms,
            "scaledown_window_ms": self.scaledown_window_ms,
            "stale_after_ms": self.stale_after_ms,
            "created_at_unix_ms": self.created_at_unix_ms,
            "updated_at_unix_ms": self.updated_at_unix_ms,
        }
        if self.id is not None:
            out["id"] = self.id
        if self.image is not None:
            out["image"] = self.image
        if self.queue_age_target_ms is not None:
            out["queue_age_target_ms"] = self.queue_age_target_ms
        if self.max_queued is not None:
            out["max_queued"] = self.max_queued
        if self.revisions is not None:
            out["revisions"] = [rev.to_dict() for rev in self.revisions]
        if self.current is not None:
            out["current"] = self.current
        if self.queue_object_id is not None:
            out["queue_object_id"] = self.queue_object_id
        if self.shape_class is not None:
            out["shape_class"] = self.shape_class
        if self.spec_digest is not None:
            out["spec_digest"] = self.spec_digest
        return out


@dataclass(frozen=True)
class FunctionAdmission:
    """Response from `POST /v1/functions/<name>/admissions`: where to send the admitted calls."""

    revision: int
    queue_name: str
    ready_replicas: int
    starting_replicas: int
    valid_for_ms: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FunctionAdmission:
        fields: dict[str, Any] = {}
        for key in ("revision", "ready_replicas", "starting_replicas", "valid_for_ms"):
            value = data.get(key)
            if isinstance(value, bool) or not isinstance(value, int) or value < 0:
                raise ValueError(f"function admission response: '{key}' must be a non-negative integer")
            fields[key] = value
        queue_name = data.get("queue_name")
        if not isinstance(queue_name, str) or not queue_name.strip():
            raise ValueError("function admission response: 'queue_name' must be a non-empty string")
        fields["queue_name"] = queue_name
        return cls(**fields)


@dataclass(frozen=True)
class FunctionPoolList:
    """Response from `GET /v1/functions` and `GET /internal/v1/functions`."""

    functions: tuple[FunctionPool, ...]

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FunctionPoolList:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for function pool list")
        raw_items = data.get("functions")
        if not isinstance(raw_items, list):
            raise ValueError("function pool list response missing 'functions' array")
        return cls(functions=tuple(FunctionPool.from_dict(item) for item in raw_items))

    def to_dict(self) -> dict[str, Any]:
        return {"functions": [fn.to_dict() for fn in self.functions]}


@dataclass(frozen=True)
class DeleteFunctionPoolResponse:
    """Response from `DELETE /v1/functions/<name>`."""

    deleted: bool
    id: str

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DeleteFunctionPoolResponse:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for delete function pool response")
        return cls(
            deleted=_strict_bool(data, "deleted"),
            id=_strict_str(data, "id", non_empty=True),
        )

    def to_dict(self) -> dict[str, Any]:
        return {"deleted": self.deleted, "id": self.id}


# ---------------------------------------------------------------------------
# Cron Triggers (`/v1/triggers/cron*`, `/internal/v1/triggers/cron`)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class CronTrigger:
    """Cron trigger record returned by `/v1/triggers/cron*` and `/internal/v1/triggers/cron`."""

    id: str
    tenant_id: int
    name: str
    expr: str
    target_function: str | None
    target_image: str | None
    spec_digest: str | None
    at_least_once: bool
    cancel_existing_run: bool
    enabled: bool
    command: tuple[str, ...] | None = None
    next_firing_unix_ms: int | None = None
    last_fired_unix_ms: int | None = None
    created_at_unix_ms: int = 0
    updated_at_unix_ms: int = 0

    @property
    def schedule_id(self) -> str:
        return self.id

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> CronTrigger:
        cron_id = _opt_str(data, "id") or _opt_str(data, "schedule_id")
        tenant_id = _opt_int(data, "tenant_id")
        name = _opt_str(data, "name")
        expr = _opt_str(data, "expr")
        at_least_once = _opt_bool(data, "at_least_once")
        cancel_existing_run = _opt_bool(data, "cancel_existing_run")
        enabled = _opt_bool(data, "enabled")
        if (
            not cron_id
            or tenant_id is None
            or not name
            or not expr
            or at_least_once is None
            or cancel_existing_run is None
            or enabled is None
        ):
            raise ValueError("cron trigger response missing required fields")
        raw_cmd = data.get("command")
        command = tuple(str(c) for c in raw_cmd) if isinstance(raw_cmd, list) else None
        return cls(
            id=cron_id,
            tenant_id=tenant_id,
            name=name,
            expr=expr,
            target_function=_opt_str(data, "target_function"),
            target_image=_opt_str(data, "target_image"),
            spec_digest=_opt_str(data, "spec_digest"),
            at_least_once=at_least_once,
            cancel_existing_run=cancel_existing_run,
            enabled=enabled,
            command=command,
            next_firing_unix_ms=_opt_int(data, "next_firing_unix_ms"),
            last_fired_unix_ms=_opt_int(data, "last_fired_unix_ms"),
            created_at_unix_ms=_opt_int(data, "created_at_unix_ms") or 0,
            updated_at_unix_ms=_opt_int(data, "updated_at_unix_ms") or 0,
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "id": self.id,
            "schedule_id": self.id,
            "tenant_id": self.tenant_id,
            "name": self.name,
            "expr": self.expr,
            "target_function": self.target_function,
            "target_image": self.target_image,
            "spec_digest": self.spec_digest,
            "at_least_once": self.at_least_once,
            "cancel_existing_run": self.cancel_existing_run,
            "enabled": self.enabled,
            "next_firing_unix_ms": self.next_firing_unix_ms,
            "last_fired_unix_ms": self.last_fired_unix_ms,
            "created_at_unix_ms": self.created_at_unix_ms,
            "updated_at_unix_ms": self.updated_at_unix_ms,
        }
        if self.command is not None:
            out["command"] = list(self.command)
        return out


@dataclass(frozen=True)
class CronTriggerList:
    """Response from `GET /v1/triggers/cron` and `GET /internal/v1/triggers/cron`."""

    triggers: tuple[CronTrigger, ...]

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> CronTriggerList:
        raw_items = data.get("triggers")
        if not isinstance(raw_items, list):
            raise ValueError("cron trigger list response missing 'triggers' array")
        return cls(triggers=tuple(CronTrigger.from_dict(item) for item in raw_items))

    def to_dict(self) -> dict[str, Any]:
        return {"triggers": [t.to_dict() for t in self.triggers]}


@dataclass(frozen=True)
class DeleteCronTriggerResponse:
    """Response from `DELETE /v1/triggers/cron/<id>`."""

    deleted: bool
    id: str

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DeleteCronTriggerResponse:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for delete cron trigger response")
        return cls(
            deleted=_strict_bool(data, "deleted"),
            id=_strict_str(data, "id", non_empty=True),
        )

    def to_dict(self) -> dict[str, Any]:
        return {"deleted": self.deleted, "id": self.id}


# ---------------------------------------------------------------------------
# Sandbox Tunnels (`/v1/sandboxes/<id>/tunnels*`)
# ---------------------------------------------------------------------------

MAX_TUNNELS_PER_SANDBOX = 16
_TUNNEL_ID_HEX_CHARS = frozenset("0123456789abcdef")


def validate_tunnel_port(port: int, label: str = "port") -> int:
    """Validate a sandbox tunnel port (integer in `1..=65535`, never a bool)."""
    if isinstance(port, bool) or not isinstance(port, int) or port < 1 or port > 65535:
        raise ValueError(f"{label} must be an integer in 1..65535, got {port!r}")
    return port


def validate_tunnel_id(tunnel_id: str, label: str = "tunnel_id") -> str:
    """Validate an opaque `tunnel-*` tunnel ID."""
    if not isinstance(tunnel_id, str):
        raise ValueError(f"{label} must be a tunnel-* string, got {tunnel_id!r}")
    return validate_opaque_id(ID_PREFIX_TUNNEL, tunnel_id)


def _has_ascii_ctrl_or_ws(value: str) -> bool:
    return any(ord(ch) < 0x21 or ord(ch) == 0x7F or ch.isspace() for ch in value)


def _has_ascii_ctrl(value: str) -> bool:
    return any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value)


class TunnelAuth(str, Enum):
    """Authentication mode for a sandbox tunnel (`"token"` or `"public"`)."""

    TOKEN = "token"
    PUBLIC = "public"

    @classmethod
    def coerce(cls, value: str | TunnelAuth) -> TunnelAuth:
        if isinstance(value, cls):
            return value
        if isinstance(value, str):
            for member in cls:
                if member.value == value:
                    return member
        raise ValueError(f"invalid TunnelAuth {value!r} (expected 'token' or 'public')")


@dataclass(frozen=True)
class TunnelCurrent:
    """Existing tunnel summary attached to HTTP `409 tunnel_conflict`."""

    tunnel_id: str
    auth: TunnelAuth

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TunnelCurrent:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for tunnel conflict 'current'")
        tunnel_id = validate_tunnel_id(_strict_str(data, "tunnel_id", non_empty=True))
        auth = TunnelAuth.coerce(_strict_str(data, "auth"))
        return cls(tunnel_id=tunnel_id, auth=auth)

    def to_dict(self) -> dict[str, Any]:
        return {
            "tunnel_id": self.tunnel_id,
            "auth": self.auth.value,
        }


@dataclass(frozen=True)
class TunnelGenerationCurrent:
    """Current tunnel generation summary attached to HTTP `409 tunnel_generation_conflict`."""

    tunnel_id: str
    generation: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TunnelGenerationCurrent:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for tunnel generation conflict 'current'")
        tunnel_id = validate_tunnel_id(_strict_str(data, "tunnel_id", non_empty=True))
        generation = _strict_u64(data, "generation", non_zero=True)
        return cls(tunnel_id=tunnel_id, generation=generation)

    def to_dict(self) -> dict[str, Any]:
        return {
            "tunnel_id": self.tunnel_id,
            "generation": self.generation,
        }


@dataclass(frozen=True)
class TunnelInfo:
    """Wire tunnel record returned by `/v1/sandboxes/<id>/tunnels*`.

    `repr()` and `str()` never include the secret `token`.
    """

    tunnel_id: str
    port: int
    url: str
    hostname: str
    auth: TunnelAuth
    token: str | None
    generation: int
    created_at_unix_ms: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TunnelInfo:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for tunnel")
        tunnel_id = validate_tunnel_id(_strict_str(data, "tunnel_id", non_empty=True))
        raw_port = data.get("port")
        port = validate_tunnel_port(raw_port, "port")
        url = _strict_str(data, "url", non_empty=True)
        if _has_ascii_ctrl_or_ws(url) or not (
            url.startswith("http://") or url.startswith("https://")
        ):
            raise ValueError("invalid tunnel 'url' (expected http:// or https:// URL)")
        scheme_sep = url.find("://") + 3
        if scheme_sep >= len(url):
            raise ValueError("invalid tunnel 'url' (missing authority)")
        hostname = _strict_str(data, "hostname", non_empty=True)
        if _has_ascii_ctrl_or_ws(hostname):
            raise ValueError("invalid tunnel 'hostname'")
        auth = TunnelAuth.coerce(_strict_str(data, "auth"))
        raw_token = data.get("token")
        if auth == TunnelAuth.PUBLIC:
            if raw_token is not None:
                raise ValueError("public tunnel must not include 'token'")
            token: str | None = None
        else:
            if not isinstance(raw_token, str) or not raw_token or _has_ascii_ctrl(raw_token):
                raise ValueError("token tunnel requires non-empty string 'token'")
            token = raw_token
        generation = _strict_u64(data, "generation", non_zero=True)
        created_at_unix_ms = _strict_u64(data, "created_at_unix_ms")
        return cls(
            tunnel_id=tunnel_id,
            port=port,
            url=url,
            hostname=hostname,
            auth=auth,
            token=token,
            generation=generation,
            created_at_unix_ms=created_at_unix_ms,
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "tunnel_id": self.tunnel_id,
            "port": self.port,
            "url": self.url,
            "hostname": self.hostname,
            "auth": self.auth.value,
            "token": self.token,
            "generation": self.generation,
            "created_at_unix_ms": self.created_at_unix_ms,
        }

    def __repr__(self) -> str:
        tok_label = "'<redacted>'" if self.token is not None else "None"
        return (
            f"TunnelInfo(tunnel_id={self.tunnel_id!r}, port={self.port}, "
            f"url={self.url!r}, hostname={self.hostname!r}, auth={self.auth.value!r}, "
            f"token={tok_label}, generation={self.generation}, "
            f"created_at_unix_ms={self.created_at_unix_ms})"
        )

    def __str__(self) -> str:
        return self.__repr__()


@dataclass(frozen=True)
class TunnelList:
    """Response from `GET /v1/sandboxes/<id>/tunnels`."""

    tunnels: tuple[TunnelInfo, ...]

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TunnelList:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for tunnel list")
        raw_items = data.get("tunnels")
        if not isinstance(raw_items, list):
            raise ValueError("tunnel list response missing 'tunnels' array")
        return cls(tunnels=tuple(TunnelInfo.from_dict(item) for item in raw_items))

    def to_dict(self) -> dict[str, Any]:
        return {"tunnels": [t.to_dict() for t in self.tunnels]}


@dataclass(frozen=True)
class DeleteTunnelResponse:
    """Response from `DELETE /v1/sandboxes/<id>/tunnels/<port>`."""

    deleted: bool
    id: str

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DeleteTunnelResponse:
        if not isinstance(data, Mapping):
            raise ValueError("expected JSON object for delete tunnel response")
        return cls(
            deleted=_strict_bool(data, "deleted"),
            id=_strict_str(data, "id", non_empty=True),
        )

    def to_dict(self) -> dict[str, Any]:
        return {"deleted": self.deleted, "id": self.id}
