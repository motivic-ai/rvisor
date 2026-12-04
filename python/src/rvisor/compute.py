"""Compute primitives for the rvisor Python SDK (Issue #210 / #212).

Implements the Modal/Temporal-inspired compute layer standing on `rvisor-infra-data`
(`Queue`, `Future`, `Dict`, `Ring`):

- **Functions** (`@rvisor.Function(...)` ephemeral, `@app.function(...)` deployed):
  `f.remote(*args, **kwargs)` (sync blocking), `f.spawn(*args, **kwargs)` (async
  non-blocking returning a `FunctionCall` backed by a real `rvisor.Future`),
  `f.map(iterable)`, `f.run_worker_once()`, and `f.serve_worker()`. Arguments and
  results travel as opaque `bytes` on the wire (`pickle` default, `bytes` opt-in).
- **Workflows & Steps** (`@rvisor.Workflow(...)` / `@app.workflow(...)`,
  `@rvisor.Step(...)` / `@app.step(...)`):
  O(1) network-call (`1` `Dict.get`) status resolution via an append-only `Ring` step
  journal + at-commit-time CAS-resolved run summary `Dict` (first commit wins — a step
  may run more than once and is recorded once). Supports durable replay, retry policies,
  ordinary Python loops/conditionals, parallel `step.spawn(...)` fan-out, and full run
  lifecycle (`start`, `status`, `wait`, `pause`, `resume`, `fork`, `cancel`).
- **Cron** (`rvisor.Cron(expr, at_least_once=..., cancel_existing_run=...)`):
  5-field UTC cron schedule with orthogonal `at_least_once` and `cancel_existing_run`
  policies and deterministic `(schedule_key, scheduled_unix_sec)` firing IDs.
- **Batch tier** (`JobTier.BATCH` + start-time bound `within`):
  Ladder `on-demand`, `spot`, `batch`; `within` bounds start time and promotes to `spot`
  if the bound expires while the fleet is busy.
- **Long-lived Services** (`@app.server(...)`, `@rvisor.Server(...)`, `ServiceSpec`):
  Thin SDK spelling aligned with `rvisor-infra-edge` Issue #212 (`balancing_policy`
  named enum — never tenant lambdas, `exposure_mode`, `per_request_router`,
  `drain_timeout_ms`, `scale_from_zero`, `auth_mode`).
- **Image Builds** (`ImageBuildRecipe` / `ImageBuildStep`):
  Multi-step build workflow specification (steps as delta snapshots, final image full).
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from contextvars import ContextVar, copy_context
from dataclasses import dataclass, field, replace
import datetime as _dt
from enum import Enum
import hashlib
import json
import math
import pickle
import secrets
import threading
import time
from typing import Any, Callable, Iterable, Iterator, Mapping, Sequence, TypeVar

from .data import (
    ABSENT,
    Dict,
    Future,
    FutureControl,
    FutureHandle,
    Queue,
    Ring,
    get_default_data_client,
)
from .data_client import DataClient
from .errors import FutureError, FutureResolvedError, RvisorError
from .types import (
    AuthModeLiteral,
    JobRuntime,
    JobTier,
    RuntimeLiteral,
    TierLiteral,
)

_T = TypeVar("_T")


# ---------------------------------------------------------------------------
# Schedule Validation & Batch Tier Policy
# ---------------------------------------------------------------------------


def validate_tier(
    tier: str | JobTier,
    *,
    within: float | None = None,
) -> tuple[JobTier, float | None]:
    """Validate compute tier (`on-demand`, `spot`, `batch`) and optional `within` start bound."""
    resolved = JobTier.coerce(tier)
    if within is not None:
        if isinstance(within, bool) or not isinstance(within, (int, float)):
            raise ValueError(f"within must be a positive number of seconds, got {type(within).__name__}")
        within_f = float(within)
        if not math.isfinite(within_f) or within_f <= 0.0:
            raise ValueError(f"within must be finite and > 0 seconds, got {within!r}")
        if resolved != JobTier.BATCH:
            raise ValueError(
                f"within={within!r} is only valid with tier='batch' (got tier={resolved.value!r})"
            )
        return resolved, within_f
    return resolved, None


def resolve_effective_tier(
    tier: str | JobTier,
    *,
    within: float | None,
    submitted_at: float,
    now: float,
    fleet_busy: bool,
) -> JobTier:
    """Resolve the active placement tier for a job at `now`.

    `within` bounds when a `batch` job starts (not when it ends).
    If `within` runs out while the fleet is still busy, the batch job starts as `spot`.
    """
    resolved, within_s = validate_tier(tier, within=within)
    if resolved == JobTier.BATCH and fleet_busy and within_s is not None:
        if (now - submitted_at) >= within_s:
            return JobTier.SPOT
    return resolved


# ---------------------------------------------------------------------------
# Retry Policy & Cron Trigger
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class RetryPolicy:
    """Durable step retry policy with bounded exponential backoff."""

    max_retries: int = 3
    initial_delay_s: float = 0.02
    backoff_factor: float = 2.0
    max_delay_s: float = 2.0

    def __post_init__(self) -> None:
        if isinstance(self.max_retries, bool) or self.max_retries < 0:
            raise ValueError(f"max_retries must be >= 0, got {self.max_retries!r}")
        if not math.isfinite(self.initial_delay_s) or self.initial_delay_s < 0.0:
            raise ValueError(f"initial_delay_s must be >= 0, got {self.initial_delay_s!r}")
        if not math.isfinite(self.backoff_factor) or self.backoff_factor < 1.0:
            raise ValueError(f"backoff_factor must be >= 1.0, got {self.backoff_factor!r}")
        if not math.isfinite(self.max_delay_s) or self.max_delay_s < 0.0:
            raise ValueError(f"max_delay_s must be >= 0, got {self.max_delay_s!r}")

    def delay_for_attempt(self, failed_attempt_index: int) -> float:
        """Compute backoff delay after failure `failed_attempt_index` (0-indexed)."""
        if self.initial_delay_s == 0.0 or self.max_delay_s == 0.0:
            return 0.0
        raw = self.initial_delay_s * (self.backoff_factor ** max(0, failed_attempt_index))
        return min(self.max_delay_s, raw)

    def to_dict(self) -> dict[str, Any]:
        return {
            "max_retries": self.max_retries,
            "initial_delay_s": self.initial_delay_s,
            "backoff_factor": self.backoff_factor,
            "max_delay_s": self.max_delay_s,
        }


def _parse_cron_field(
    token: str,
    lo: int,
    hi: int,
    *,
    field_name: str,
    allow_sunday_7: bool = False,
) -> tuple[frozenset[int], bool]:
    """Parse one 5-field cron component; returns `(allowed_values, is_wildcard)`."""
    raw = token.strip()
    if not raw:
        raise ValueError(f"empty cron {field_name} field")
    if raw == "*":
        return frozenset(range(lo, hi + 1)), True

    values: set[int] = set()
    max_input = 7 if allow_sunday_7 else hi
    for part in raw.split(","):
        part = part.strip()
        if not part:
            raise ValueError(f"empty list element in cron {field_name}: {token!r}")
        if "/" in part:
            base, step_s = part.split("/", 1)
            if not step_s.isascii() or not step_s.isdigit():
                raise ValueError(f"invalid cron {field_name} step: {part!r}")
            step = int(step_s)
            if step < 1:
                raise ValueError(f"cron {field_name} step must be >= 1: {part!r}")
        else:
            base = part
            step = 1

        if base == "*":
            start, end = lo, hi
        elif "-" in base:
            a_s, b_s = base.split("-", 1)
            if not (a_s.isascii() and a_s.isdigit() and b_s.isascii() and b_s.isdigit()):
                raise ValueError(f"invalid cron {field_name} range: {part!r}")
            start, end = int(a_s), int(b_s)
            if start < lo or end > max_input or start > end:
                raise ValueError(f"cron {field_name} range out of bounds [{lo}..{max_input}]: {part!r}")
        else:
            if not base.isascii() or not base.isdigit():
                raise ValueError(f"invalid cron {field_name} value: {part!r}")
            start = int(base)
            if start < lo or start > max_input:
                raise ValueError(f"cron {field_name} value out of bounds [{lo}..{max_input}]: {part!r}")
            if allow_sunday_7 and start == 7 and "/" in part:
                start = 0
            end = hi if "/" in part else start

        for v in range(start, end + 1, step):
            values.add(0 if (allow_sunday_7 and v == 7) else v)

    if not values:
        raise ValueError(f"cron {field_name} matched no values: {token!r}")
    return frozenset(values), False


@dataclass(frozen=True)
class Cron:
    """Standard 5-field UTC cron trigger with orthogonal delivery and overlap policies.

    Per Issue #210:
    - `at_least_once`: firing at least once (with deterministic `firing_id` dedup).
    - `cancel_existing_run`: cancel a prior run that is still going when the next fires.
    These two settings are strictly orthogonal booleans.
    """

    expr: str
    at_least_once: bool = True
    cancel_existing_run: bool = False
    timezone: str = "UTC"

    _minutes: frozenset[int] = field(init=False, repr=False, compare=False)
    _hours: frozenset[int] = field(init=False, repr=False, compare=False)
    _doms: frozenset[int] = field(init=False, repr=False, compare=False)
    _months: frozenset[int] = field(init=False, repr=False, compare=False)
    _dows: frozenset[int] = field(init=False, repr=False, compare=False)
    _dom_wild: bool = field(init=False, repr=False, compare=False)
    _dow_wild: bool = field(init=False, repr=False, compare=False)

    def __post_init__(self) -> None:
        if not isinstance(self.expr, str) or not self.expr.strip():
            raise ValueError("Cron expr must be a non-empty 5-field string")
        if not isinstance(self.at_least_once, bool):
            raise ValueError("Cron at_least_once must be a bool")
        if not isinstance(self.cancel_existing_run, bool):
            raise ValueError("Cron cancel_existing_run must be a bool")
        if self.timezone.strip().upper() != "UTC":
            raise ValueError(f"only timezone='UTC' is supported currently, got {self.timezone!r}")
        parts = self.expr.split()
        if len(parts) != 5:
            raise ValueError(
                f"Cron expr must have exactly 5 whitespace-separated fields (min hour dom mon dow), got {self.expr!r}"
            )
        mins, _ = _parse_cron_field(parts[0], 0, 59, field_name="minute")
        hrs, _ = _parse_cron_field(parts[1], 0, 23, field_name="hour")
        doms, dom_wild = _parse_cron_field(parts[2], 1, 31, field_name="day-of-month")
        mons, _ = _parse_cron_field(parts[3], 1, 12, field_name="month")
        dows, dow_wild = _parse_cron_field(
            parts[4], 0, 6, field_name="day-of-week", allow_sunday_7=True
        )
        object.__setattr__(self, "_minutes", mins)
        object.__setattr__(self, "_hours", hrs)
        object.__setattr__(self, "_doms", doms)
        object.__setattr__(self, "_months", mons)
        object.__setattr__(self, "_dows", dows)
        object.__setattr__(self, "_dom_wild", dom_wild)
        object.__setattr__(self, "_dow_wild", dow_wild)

    def matches(self, dt: _dt.datetime) -> bool:
        """Return True if UTC datetime `dt` (truncated to minute) matches this schedule."""
        utc = dt.astimezone(_dt.timezone.utc) if dt.tzinfo is not None else dt
        if utc.month not in self._months or utc.hour not in self._hours or utc.minute not in self._minutes:
            return False
        # Convert Python weekday (Mon=0..Sun=6) to cron dow (Sun=0, Mon=1..Sat=6).
        cron_dow = (utc.weekday() + 1) % 7
        dom_ok = utc.day in self._doms
        dow_ok = cron_dow in self._dows
        if self._dom_wild and self._dow_wild:
            return True
        if self._dom_wild:
            return dow_ok
        if self._dow_wild:
            return dom_ok
        return dom_ok or dow_ok

    def next_fire_after(self, unix_ts: float) -> int:
        """Return the next matching UTC Unix timestamp (integer seconds, minute-aligned) strictly after `unix_ts`."""
        base_min = (int(math.floor(unix_ts)) // 60 + 1) * 60
        cur = _dt.datetime.fromtimestamp(base_min, tz=_dt.timezone.utc)
        # Search up to 8 years (covers Feb 29 even across non-leap century boundaries like 2096 -> 2104).
        limit = cur + _dt.timedelta(days=366 * 8 + 2)
        while cur <= limit:
            if cur.month not in self._months:
                ny = cur.year + (1 if cur.month == 12 else 0)
                nm = 1 if cur.month == 12 else cur.month + 1
                cur = _dt.datetime(ny, nm, 1, 0, 0, tzinfo=_dt.timezone.utc)
                continue
            cron_dow = (cur.weekday() + 1) % 7
            dom_ok = cur.day in self._doms
            dow_ok = cron_dow in self._dows
            day_ok = (
                True
                if (self._dom_wild and self._dow_wild)
                else (dow_ok if self._dom_wild else (dom_ok if self._dow_wild else (dom_ok or dow_ok)))
            )
            if not day_ok:
                cur = (cur + _dt.timedelta(days=1)).replace(hour=0, minute=0)
                continue
            if cur.hour not in self._hours:
                cur = (cur + _dt.timedelta(hours=1)).replace(minute=0)
                continue
            if cur.minute not in self._minutes:
                cur = cur + _dt.timedelta(minutes=1)
                continue
            return int(cur.timestamp())
        raise ValueError(f"Cron expression {self.expr!r} has no matching fire time within 8 years")

    @staticmethod
    def firing_id(schedule_key: str, scheduled_unix_sec: int) -> str:
        """Deterministic idempotency ID derived from `(schedule_key, scheduled_unix_sec)`."""
        key = schedule_key.strip()
        if not key:
            raise ValueError("schedule_key must not be empty")
        digest = hashlib.sha256(f"rvisor-cron-v1:{key}:{int(scheduled_unix_sec)}".encode("utf-8")).hexdigest()
        return f"cron-{digest[:24]}"

    def to_dict(self) -> dict[str, Any]:
        return {
            "expr": self.expr,
            "at_least_once": self.at_least_once,
            "cancel_existing_run": self.cancel_existing_run,
            "timezone": self.timezone,
        }

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> Cron:
        return cls(
            expr=str(data["expr"]),
            at_least_once=bool(data.get("at_least_once", True)),
            cancel_existing_run=bool(data.get("cancel_existing_run", False)),
            timezone=str(data.get("timezone", "UTC")),
        )


# ---------------------------------------------------------------------------
# Long-Lived Service Pool Configuration (Issue #212 Thin SDK Seam)
# ---------------------------------------------------------------------------


class BalancingPolicy(str, Enum):
    """Named load-balancing policy for a service pool (never tenant code)."""

    ROUND_ROBIN = "round_robin"
    LEAST_IN_FLIGHT = "least_in_flight"
    BOUNDED_CONSISTENT_HASH = "bounded_consistent_hash"
    LEAST_LOADED_REPORTED = "least_loaded_reported"

    @classmethod
    def coerce(cls, value: str | BalancingPolicy) -> BalancingPolicy:
        if callable(value):
            raise TypeError(
                "balancing_policy must be a named BalancingPolicy, never a Python callable/lambda"
            )
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise TypeError(f"balancing_policy must be str or BalancingPolicy, got {type(value).__name__}")
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid BalancingPolicy {value!r} (expected one of: "
            f"{', '.join(m.value for m in cls)})"
        )


class ExposureMode(str, Enum):
    """Ingress exposure mode for a long-lived service (Issue #101 / #212)."""

    SHARED_PROXY = "shared_proxy"
    PUBLIC_IPV6 = "public_ipv6"
    DEDICATED_URL = "dedicated_url"

    @classmethod
    def coerce(cls, value: str | ExposureMode) -> ExposureMode:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid ExposureMode {value!r} (expected 'shared_proxy', 'public_ipv6', or 'dedicated_url')"
        )


class AuthMode(str, Enum):
    """Edge authentication mode checked before waking replicas from zero (Issue #212)."""

    PUBLIC = "public"
    BEARER_TOKEN = "bearer_token"

    @classmethod
    def coerce(cls, value: str | AuthMode) -> AuthMode:
        if isinstance(value, cls):
            return value
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(f"invalid AuthMode {value!r} (expected 'public' or 'bearer_token')")


@dataclass(frozen=True)
class ScaleFromZeroConfig:
    """Scale-from-zero hold buffer configuration backed by `/v1/internal/ingress/wakeup`."""

    hold_timeout_ms: int = 10_000
    max_held_requests: int = 256
    max_held_bytes: int = 4 * 1024 * 1024

    def __post_init__(self) -> None:
        if self.hold_timeout_ms < 0:
            raise ValueError("hold_timeout_ms must be >= 0")
        if self.max_held_requests < 0:
            raise ValueError("max_held_requests must be >= 0")
        if self.max_held_bytes < 0:
            raise ValueError("max_held_bytes must be >= 0")

    def to_dict(self) -> dict[str, Any]:
        return {
            "hold_timeout_ms": self.hold_timeout_ms,
            "max_held_requests": self.max_held_requests,
            "max_held_bytes": self.max_held_bytes,
        }


def _validate_hash_key_source(source: str) -> str:
    s = source.strip()
    if s == "client_ip":
        return s
    if s.startswith("header:") and len(s) > len("header:") and s[len("header:"):].strip():
        return s
    if s.startswith("cookie:") and len(s) > len("cookie:") and s[len("cookie:"):].strip():
        return s
    raise ValueError(
        f"invalid hash_key_source {source!r} (expected 'client_ip', 'header:<name>', or 'cookie:<name>')"
    )


@dataclass(frozen=True)
class ServiceSpec:
    """Backend-aligned configuration record for a long-lived service replica pool (Issue #212)."""

    name: str
    port: int
    app_name: str | None = None
    ephemeral: bool = True
    balancing_policy: BalancingPolicy = BalancingPolicy.LEAST_IN_FLIGHT
    hash_key_source: str | None = None
    load_factor_pct: int = 125
    exposure_mode: ExposureMode = ExposureMode.SHARED_PROXY
    per_request_router: bool = True
    drain_timeout: float = 30.0
    scale_from_zero: ScaleFromZeroConfig = field(default_factory=ScaleFromZeroConfig)
    auth_mode: AuthMode = AuthMode.PUBLIC
    min_replicas: int = 0
    max_replicas: int = 16
    target_in_flight: int = 32
    tier: JobTier = JobTier.ON_DEMAND
    runtime: JobRuntime = JobRuntime.RVISOR
    image: Any = None
    cpu_millis: int = 1000
    memory_mib: int = 512

    def __post_init__(self) -> None:
        if not self.name.strip():
            raise ValueError("ServiceSpec.name must not be empty")
        if isinstance(self.port, bool) or not (1 <= self.port <= 65535):
            raise ValueError(f"ServiceSpec.port must be in 1..65535, got {self.port!r}")
        policy = BalancingPolicy.coerce(self.balancing_policy)
        object.__setattr__(self, "balancing_policy", policy)
        object.__setattr__(self, "exposure_mode", ExposureMode.coerce(self.exposure_mode))
        object.__setattr__(self, "auth_mode", AuthMode.coerce(self.auth_mode))
        object.__setattr__(self, "tier", JobTier.coerce(self.tier))
        object.__setattr__(self, "runtime", JobRuntime.coerce(self.runtime))
        if policy == BalancingPolicy.BOUNDED_CONSISTENT_HASH:
            if not self.hash_key_source:
                raise ValueError(
                    "hash_key_source ('client_ip', 'header:<name>', or 'cookie:<name>') "
                    "is required when balancing_policy='bounded_consistent_hash'"
                )
            object.__setattr__(self, "hash_key_source", _validate_hash_key_source(self.hash_key_source))
        elif self.hash_key_source is not None:
            object.__setattr__(self, "hash_key_source", _validate_hash_key_source(self.hash_key_source))
        if self.load_factor_pct < 100:
            raise ValueError(f"load_factor_pct must be >= 100, got {self.load_factor_pct}")
        if isinstance(self.drain_timeout, bool) or not math.isfinite(float(self.drain_timeout)) or float(self.drain_timeout) < 0.0:
            raise ValueError(f"drain_timeout must be finite and >= 0, got {self.drain_timeout!r}")
        object.__setattr__(self, "drain_timeout", float(self.drain_timeout))
        if self.min_replicas < 0 or self.max_replicas < max(1, self.min_replicas):
            raise ValueError(
                f"invalid replica bounds: min_replicas={self.min_replicas}, max_replicas={self.max_replicas}"
            )
        if self.target_in_flight < 1:
            raise ValueError(f"target_in_flight must be >= 1, got {self.target_in_flight}")

    def to_dict(self) -> dict[str, Any]:
        policy_obj: dict[str, Any] = {"policy": self.balancing_policy.value}
        if self.balancing_policy == BalancingPolicy.BOUNDED_CONSISTENT_HASH:
            policy_obj["key_source"] = self.hash_key_source
            policy_obj["load_factor_pct"] = self.load_factor_pct
        return {
            "name": self.name,
            "app_name": self.app_name,
            "ephemeral": self.ephemeral,
            "port": self.port,
            "balancing_policy": self.balancing_policy.value,
            "balancing": policy_obj,
            "exposure_mode": self.exposure_mode.value,
            "per_request_router": self.per_request_router,
            "drain_timeout_ms": int(round(self.drain_timeout * 1000.0)),
            "scale_from_zero": self.scale_from_zero.to_dict(),
            "auth_mode": self.auth_mode.value,
            "min_replicas": self.min_replicas,
            "max_replicas": self.max_replicas,
            "target_in_flight": self.target_in_flight,
            "tier": self.tier.value,
            "runtime": self.runtime.value,
            "cpu_millis": self.cpu_millis,
            "memory_mib": self.memory_mib,
        }


class ServiceHandle:
    """Thin SDK wrapper around a served replica pool (`@app.server(...)` / `@rvisor.Server(...)`)."""

    def __init__(self, fn: Callable[..., Any], spec: ServiceSpec) -> None:
        self._fn = fn
        self.spec = spec
        self.__name__ = getattr(fn, "__name__", spec.name)
        self.__doc__ = getattr(fn, "__doc__", None)

    def local(self, *args: Any, **kwargs: Any) -> Any:
        return self._fn(*args, **kwargs)

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        return self._fn(*args, **kwargs)


# ---------------------------------------------------------------------------
# Multi-Step Image Build Recipe (Issue #210: steps delta, final image full)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ImageBuildStep:
    """One Dockerfile-equivalent step inside an `ImageBuildRecipe`."""

    instruction: str
    args: str
    snapshot_mode: str = "delta"

    def render_dockerfile_line(self) -> str:
        return f"{self.instruction} {self.args}"

    def to_dict(self) -> dict[str, Any]:
        return {
            "instruction": self.instruction,
            "args": self.args,
            "snapshot_mode": self.snapshot_mode,
        }


@dataclass(frozen=True)
class ImageBuildRecipe:
    """Declarative multi-step image build workflow (`JobKind::ImageBuild`).

    Per Issue #210 & `contracts.md` section 3: intermediate steps snapshot as deltas
    (`snapshot_mode="delta"`), and the final produced image is a full snapshot
    (`final_snapshot_mode="full"`).
    """

    base_image: str
    steps: tuple[ImageBuildStep, ...] = ()
    final_snapshot_mode: str = "full"
    no_cache: bool = False
    dockerfile_override: str | None = None

    def to_dockerfile(self) -> str:
        if self.dockerfile_override is not None:
            return self.dockerfile_override
        lines = [f"FROM {self.base_image}"]
        lines.extend(step.render_dockerfile_line() for step in self.steps)
        return "\n".join(lines) + "\n"

    def to_dict(self) -> dict[str, Any]:
        return {
            "base_image": self.base_image,
            "steps": [s.to_dict() for s in self.steps],
            "final_snapshot_mode": self.final_snapshot_mode,
            "no_cache": self.no_cache,
            "dockerfile": self.to_dockerfile(),
        }


# ---------------------------------------------------------------------------
# Wire Payload Codecs (Bytes on Wire; SDK Encodes/Decodes)
# ---------------------------------------------------------------------------


def _validate_serialize(serialize: str) -> str:
    s = serialize.strip().lower()
    if s not in ("pickle", "bytes"):
        raise ValueError(f"invalid serialize mode {serialize!r} (expected 'pickle' or 'bytes')")
    return s


def _encode_call_args(args: tuple[Any, ...], kwargs: dict[str, Any], serialize: str) -> bytes:
    if serialize == "bytes":
        if kwargs or len(args) != 1 or not isinstance(args[0], (bytes, bytearray, memoryview)):
            raise TypeError(
                "serialize='bytes' functions accept exactly one positional bytes-like argument and no kwargs"
            )
        return bytes(args[0])
    return pickle.dumps((args, kwargs), protocol=pickle.HIGHEST_PROTOCOL)


def _decode_call_args(payload: bytes, serialize: str) -> tuple[tuple[Any, ...], dict[str, Any]]:
    if serialize == "bytes":
        return (payload,), {}
    args, kwargs = pickle.loads(payload)
    return tuple(args), dict(kwargs)


def _encode_result_value(value: Any, serialize: str) -> bytes:
    if serialize == "bytes":
        if not isinstance(value, (bytes, bytearray, memoryview)):
            raise TypeError(
                f"serialize='bytes' function must return bytes-like object, got {type(value).__name__}"
            )
        return bytes(value)
    return pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL)


def _decode_result_value(payload: bytes, serialize: str) -> Any:
    if serialize == "bytes":
        return payload
    return pickle.loads(payload)


# ---------------------------------------------------------------------------
# Function Primitive (`@rvisor.Function`, `@app.function`)
# ---------------------------------------------------------------------------


class FunctionCall:
    """Async handle returned by `fn.spawn(...)`, backed by a real `rvisor.Future`."""

    def __init__(
        self,
        *,
        call_id: str,
        future_handle: FutureHandle,
        serialize: str = "pickle",
        function_name: str = "",
    ) -> None:
        self.call_id = call_id
        self.future = future_handle
        self._serialize = _validate_serialize(serialize)
        self.function_name = function_name

    @property
    def object_id(self) -> int:
        return self.future.object_id

    def poll(self) -> tuple[bool, Any]:
        """Non-blocking check: returns `(False, None)` if pending, or `(True, value)` if resolved."""
        raw = self.future.poll()
        if raw is None:
            return False, None
        return True, _decode_result_value(raw, self._serialize)

    def done(self) -> bool:
        return self.future.done()

    def get(self, *, timeout: float | None = 30.0) -> Any:
        """Block until the remote invocation resolves and return the decoded value."""
        raw = self.future.get(timeout=timeout)
        return _decode_result_value(raw, self._serialize)

    def serialize(self) -> bytes:
        """Serialize the underlying `FutureHandle` so another process/sandbox can await it."""
        return self.future.serialize()

    def __await__(self) -> Any:
        async def _wait() -> Any:
            raw = await self.future
            return _decode_result_value(raw, self._serialize)

        return _wait().__await__()


class _FunctionOptionsProxy:
    """Invocation handle returned by `fn.with_options(timeout=..., tier=..., within=...)`."""

    def __init__(
        self,
        handle: FunctionHandle,
        *,
        timeout: float | None = 30.0,
        tier: TierLiteral | JobTier | None = None,
        within: float | None = None,
        data_client: DataClient | None = None,
    ) -> None:
        self._handle = handle
        self._timeout = timeout
        self._tier = tier
        self._within = within
        self._data_client = data_client

    def with_options(
        self,
        *,
        timeout: float | None = None,
        tier: TierLiteral | JobTier | None = None,
        within: float | None = None,
        data_client: DataClient | None = None,
    ) -> _FunctionOptionsProxy:
        return _FunctionOptionsProxy(
            self._handle,
            timeout=self._timeout if timeout is None else timeout,
            tier=self._tier if tier is None else tier,
            within=self._within if within is None else within,
            data_client=self._data_client if data_client is None else data_client,
        )

    def spawn(self, *args: Any, **kwargs: Any) -> FunctionCall:
        return self._handle._spawn_with_options(
            args,
            kwargs,
            tier=self._tier,
            within=self._within,
            data_client=self._data_client,
        )

    def remote(self, *args: Any, **kwargs: Any) -> Any:
        return self.spawn(*args, **kwargs).get(timeout=self._timeout)

    def map(self, items: Iterable[Any]) -> list[Any]:
        calls = [self.spawn(item) for item in items]
        return [c.get(timeout=self._timeout) for c in calls]


class FunctionHandle:
    """Modal-style remote function (`@rvisor.Function()` ephemeral or `@app.function()` deployed).

    Arguments and results are encoded as opaque `bytes` on the wire. Invocations travel
    through a real `rvisor-infra-data` `Queue` (input) and `Future` (output), so
    `spawn()`, `remote()`, `map()`, and cross-process workers share the same wire path.
    """

    def __init__(
        self,
        fn: Callable[..., _T],
        *,
        name: str | None = None,
        app: Any = None,
        tier: TierLiteral | JobTier = "spot",
        within: float | None = None,
        runtime: RuntimeLiteral | JobRuntime = "rvisor",
        image: Any = None,
        schedule: Cron | None = None,
        serialize: str = "pickle",
        cpu_millis: int = 1000,
        memory_mib: int = 512,
        auto_worker: bool = True,
        worker_concurrency: int = 4,
    ) -> None:
        resolved_tier, within_s = validate_tier(tier, within=within)
        rt = JobRuntime.coerce(runtime)
        if schedule is not None and not isinstance(schedule, Cron):
            raise TypeError(f"schedule must be a Cron instance, got {type(schedule).__name__}")
        if worker_concurrency < 1:
            raise ValueError(f"worker_concurrency must be >= 1, got {worker_concurrency}")

        self._fn = fn
        self._app = app
        self.ephemeral = app is None
        self.name = name or getattr(fn, "__name__", "anonymous")
        self.qualified_name = f"{app.name}.{self.name}" if app is not None else self.name
        self.tier = resolved_tier
        self.within = within_s
        self.runtime = rt
        self.image = image
        self.schedule = schedule
        self.serialize = _validate_serialize(serialize)
        self.cpu_millis = int(cpu_millis)
        self.memory_mib = int(memory_mib)
        self._auto_worker = bool(auto_worker)
        self._worker_concurrency = int(worker_concurrency)

        self.__name__ = getattr(fn, "__name__", self.name)
        self.__doc__ = getattr(fn, "__doc__", None)
        self.__wrapped__ = fn

        self._lock = threading.Lock()
        self._queues: dict[tuple[int, int], Queue] = {}
        self._workers: dict[tuple[int, int], tuple[threading.Event, list[threading.Thread]]] = {}

    def _queue_name(self) -> str | None:
        if self.ephemeral:
            return None
        return f"fnq:{self.qualified_name}"

    def _get_queue(
        self,
        data_client: DataClient | None = None,
    ) -> tuple[Queue, DataClient, tuple[int, int]]:
        dc = data_client if data_client is not None else get_default_data_client(app=self._app)
        frame = _get_active_app_frame()
        frame_key = id(frame) if (frame is not None and (self._app is None or frame.app is self._app)) else 0
        key = (id(dc), frame_key)
        with self._lock:
            q = self._queues.get(key)
            if q is None:
                q_kwargs: dict[str, Any] = {
                    "codec": "bytes",
                    "data_client": dc,
                }
                if self._app is not None:
                    q_kwargs["app"] = self._app
                q = Queue(self._queue_name(), **q_kwargs)
                self._queues[key] = q
                if frame is not None and (self._app is None or frame.app is self._app):
                    def _cleanup_queue(cache_key: tuple[int, int] = key) -> None:
                        self.stop_worker(_cache_key=cache_key)
                        with self._lock:
                            self._queues.pop(cache_key, None)

                    frame.register_cleanup(_cleanup_queue)
            return q, dc, key

    def _ensure_auto_worker(self, q: Queue, dc: DataClient, cache_key: tuple[int, int]) -> None:
        if not self._auto_worker:
            return
        with self._lock:
            existing = self._workers.get(cache_key)
            if existing is not None and not existing[0].is_set():
                return
            stop_ev = threading.Event()
            threads: list[threading.Thread] = []
            for idx in range(self._worker_concurrency):
                t = threading.Thread(
                    target=self._worker_loop,
                    args=(q, dc, stop_ev),
                    name=f"rvisor-fn-{self.name}-{idx}",
                    daemon=True,
                )
                threads.append(t)
            self._workers[cache_key] = (stop_ev, threads)
        for t in threads:
            t.start()

    def stop_worker(self, *, _cache_key: tuple[int, int] | None = None) -> None:
        """Stop local auto-worker threads (for one frame key or all keys) and join them."""
        pools: list[tuple[threading.Event, list[threading.Thread]]] = []
        with self._lock:
            if _cache_key is not None:
                entry = self._workers.pop(_cache_key, None)
                if entry is not None:
                    pools.append(entry)
            else:
                pools.extend(self._workers.values())
                self._workers.clear()
        for stop_ev, _ in pools:
            stop_ev.set()
        for _, threads in pools:
            for t in threads:
                if t is not threading.current_thread():
                    t.join(timeout=2.0)

    def _execute_envelope(self, raw_env: bytes, dc: DataClient) -> None:
        try:
            env = pickle.loads(raw_env)
            future_oid: int = env["future_oid"]
            write_token: int = env["write_token"]
            args_bytes: bytes = env["args_bytes"]
        except BaseException as exc:
            if isinstance(exc, (KeyboardInterrupt, SystemExit)):
                raise
            # Malformed queue envelope: ignore safely without killing the worker thread.
            return
        ctrl = FutureControl(
            client=dc,
            object_id=future_oid,
            write_token=write_token,
            codec="bytes",
        )
        try:
            args, kwargs = _decode_call_args(args_bytes, self.serialize)
            res = self._fn(*args, **kwargs)
            res_bytes = _encode_result_value(res, self.serialize)
            try:
                ctrl.result(res_bytes)
            except FutureResolvedError:
                pass
        except BaseException as exc:
            if isinstance(exc, (KeyboardInterrupt, SystemExit)):
                raise
            try:
                ctrl.err(exc)
            except FutureResolvedError:
                pass

    def _worker_loop(self, q: Queue, dc: DataClient, stop_ev: threading.Event) -> None:
        while not stop_ev.is_set():
            try:
                msg = q.get(timeout=0.08, visibility_timeout=30.0)
            except RvisorError:
                if stop_ev.is_set():
                    break
                time.sleep(0.02)
                continue
            if msg is None:
                continue
            try:
                self._execute_envelope(msg.value, dc)
            finally:
                try:
                    msg.ack()
                except RvisorError:
                    pass

    def run_worker_once(
        self,
        *,
        timeout: float = 2.0,
        data_client: DataClient | None = None,
    ) -> bool:
        """Pull and execute at most one queued invocation from `rvisor-infra-data`."""
        q, dc, _ = self._get_queue(data_client=data_client)
        msg = q.get(timeout=timeout, visibility_timeout=30.0)
        if msg is None:
            return False
        try:
            self._execute_envelope(msg.value, dc)
        finally:
            msg.ack()
        return True

    @contextmanager
    def serve_worker(
        self,
        *,
        concurrency: int = 1,
        data_client: DataClient | None = None,
    ) -> Iterator[None]:
        """Run `concurrency` worker threads draining this function's real `rvisor.Queue`."""
        if concurrency < 1:
            raise ValueError(f"concurrency must be >= 1, got {concurrency}")
        q, dc, _ = self._get_queue(data_client=data_client)
        stop_ev = threading.Event()
        threads: list[threading.Thread] = []
        for idx in range(concurrency):
            t = threading.Thread(
                target=self._worker_loop,
                args=(q, dc, stop_ev),
                name=f"rvisor-fn-serve-{self.name}-{idx}",
                daemon=True,
            )
            t.start()
            threads.append(t)
        try:
            yield
        finally:
            stop_ev.set()
            for t in threads:
                t.join(timeout=2.0)

    def with_options(
        self,
        *,
        timeout: float | None = 30.0,
        tier: TierLiteral | JobTier | None = None,
        within: float | None = None,
        data_client: DataClient | None = None,
    ) -> _FunctionOptionsProxy:
        """Return a bound handle overriding per-call `timeout`, `tier`, or `within`."""
        return _FunctionOptionsProxy(
            self,
            timeout=timeout,
            tier=tier,
            within=within,
            data_client=data_client,
        )

    def _spawn_with_options(
        self,
        args: tuple[Any, ...],
        kwargs: dict[str, Any],
        *,
        tier: TierLiteral | JobTier | None = None,
        within: float | None = None,
        data_client: DataClient | None = None,
    ) -> FunctionCall:
        resolved_tier, within_s = validate_tier(
            self.tier if tier is None else tier,
            within=self.within if within is None else within,
        )
        args_bytes = _encode_call_args(args, kwargs, self.serialize)
        q, dc, cache_key = self._get_queue(data_client=data_client)
        f_kwargs: dict[str, Any] = {"codec": "bytes", "data_client": dc}
        if self._app is not None:
            f_kwargs["app"] = self._app
        fut = Future(**f_kwargs)
        call_id = f"call-{secrets.token_hex(8)}"
        envelope = pickle.dumps(
            {
                "call_id": call_id,
                "function": self.qualified_name,
                "future_oid": fut.object_id,
                "write_token": fut.write_token,
                "args_bytes": args_bytes,
                "tier": resolved_tier.value,
                "within_s": within_s,
                "runtime": self.runtime.value,
                "submitted_at": time.time(),
            },
            protocol=pickle.HIGHEST_PROTOCOL,
        )
        q.put(envelope)
        self._ensure_auto_worker(q, dc, cache_key)
        return FunctionCall(
            call_id=call_id,
            future_handle=fut.read_handle(),
            serialize=self.serialize,
            function_name=self.qualified_name,
        )

    def spawn(self, *args: Any, **kwargs: Any) -> FunctionCall:
        """Enqueue an invocation on `rvisor-infra-data` and return a `FunctionCall` immediately."""
        return self._spawn_with_options(args, kwargs)

    def remote(self, *args: Any, **kwargs: Any) -> Any:
        """Invoke remotely and block until the result is returned (or raise `FutureError`).

        Use `fn.with_options(timeout=..., tier=...).remote(...)` to override invocation options.
        """
        return self.spawn(*args, **kwargs).get(timeout=30.0)

    def map(self, items: Iterable[Any]) -> list[Any]:
        """Fan out invocations across `items` concurrently and return results in input order."""
        calls = [self.spawn(item) for item in items]
        return [c.get(timeout=30.0) for c in calls]

    def local(self, *args: Any, **kwargs: Any) -> _T:
        """Execute the underlying Python function directly in-process."""
        return self._fn(*args, **kwargs)

    def __call__(self, *args: Any, **kwargs: Any) -> _T:
        """Preserve direct-call compatibility (`@app.function` / `@rvisor.App('name')`)."""
        if self._app is not None and _get_active_app_frame() is None:
            with self._app.run():
                return self._fn(*args, **kwargs)
        return self._fn(*args, **kwargs)

    def to_spec_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "qualified_name": self.qualified_name,
            "app_name": self._app.name if self._app is not None else None,
            "ephemeral": self.ephemeral,
            "tier": self.tier.value,
            "within_s": self.within,
            "runtime": self.runtime.value,
            "serialize": self.serialize,
            "cpu_millis": self.cpu_millis,
            "memory_mib": self.memory_mib,
            "schedule": self.schedule.to_dict() if self.schedule is not None else None,
        }


# ---------------------------------------------------------------------------
# Workflow & Step Primitives (O(1) Run Resolution + CAS First-Commit-Wins)
# ---------------------------------------------------------------------------


class _WorkflowPausedSignal(BaseException):
    """Internal control signal raised at a step boundary when a run is paused."""


class _WorkflowCancelledSignal(BaseException):
    """Internal control signal raised at a step boundary when a run is cancelled."""


@dataclass(frozen=True)
class StepRecord:
    """Committed step record embedded in a `WorkflowRunStatus` snapshot."""

    step_key: str
    step_name: str
    state: str  # "completed" | "failed"
    attempt_count: int
    result_bytes: bytes | None = None
    error: str | None = None
    committed_at_unix_ms: int = 0
    journal_seq: int = 0

    def decode_result(self, serialize: str = "pickle") -> Any:
        if self.result_bytes is None:
            return None
        return _decode_result_value(self.result_bytes, serialize)


@dataclass(frozen=True)
class WorkflowRunStatus:
    """Complete workflow run state resolved in **O(1)** (`1` `Dict.get` call)."""

    run_id: str
    workflow_name: str
    app_name: str | None
    state: str  # "pending" | "running" | "paused" | "completed" | "failed" | "cancelled"
    tier: str
    within_s: float | None
    runtime: str
    attempt: int
    parent_run_id: str | None
    firing_id: str | None
    created_at_unix_ms: int
    updated_at_unix_ms: int
    steps: Mapping[str, StepRecord]
    output_bytes: bytes | None = None
    error: str | None = None
    args_bytes: bytes = b""
    serialize: str = "pickle"

    def decode_output(self) -> Any:
        if self.output_bytes is None:
            return None
        return _decode_result_value(self.output_bytes, self.serialize)

    @property
    def completed_step_keys(self) -> tuple[str, ...]:
        return tuple(k for k, s in self.steps.items() if s.state == "completed")


def _encode_run_envelope(st: WorkflowRunStatus, future_meta: tuple[int, int, int]) -> bytes:
    f_oid, f_rtok, f_wtok = future_meta
    return pickle.dumps(
        {
            "run_id": st.run_id,
            "workflow_name": st.workflow_name,
            "app_name": st.app_name,
            "state": st.state,
            "tier": st.tier,
            "within_s": st.within_s,
            "runtime": st.runtime,
            "attempt": st.attempt,
            "parent_run_id": st.parent_run_id,
            "firing_id": st.firing_id,
            "created_at_unix_ms": st.created_at_unix_ms,
            "updated_at_unix_ms": st.updated_at_unix_ms,
            "steps": {
                k: {
                    "step_key": v.step_key,
                    "step_name": v.step_name,
                    "state": v.state,
                    "attempt_count": v.attempt_count,
                    "result_bytes": v.result_bytes,
                    "error": v.error,
                    "committed_at_unix_ms": v.committed_at_unix_ms,
                    "journal_seq": v.journal_seq,
                }
                for k, v in st.steps.items()
            },
            "output_bytes": st.output_bytes,
            "error": st.error,
            "_future_object_id": f_oid,
            "_future_read_token": f_rtok,
            "_future_write_token": f_wtok,
            "args_bytes": st.args_bytes,
            "serialize": st.serialize,
        },
        protocol=pickle.HIGHEST_PROTOCOL,
    )


def _decode_run_envelope(raw: bytes) -> tuple[WorkflowRunStatus, tuple[int, int, int]]:
    d = pickle.loads(raw)
    steps = {
        k: StepRecord(
            step_key=v["step_key"],
            step_name=v["step_name"],
            state=v["state"],
            attempt_count=int(v["attempt_count"]),
            result_bytes=v["result_bytes"],
            error=v["error"],
            committed_at_unix_ms=int(v["committed_at_unix_ms"]),
            journal_seq=int(v["journal_seq"]),
        )
        for k, v in d["steps"].items()
    }
    st = WorkflowRunStatus(
        run_id=d["run_id"],
        workflow_name=d["workflow_name"],
        app_name=d["app_name"],
        state=d["state"],
        tier=d["tier"],
        within_s=d["within_s"],
        runtime=d["runtime"],
        attempt=int(d["attempt"]),
        parent_run_id=d["parent_run_id"],
        firing_id=d["firing_id"],
        created_at_unix_ms=int(d["created_at_unix_ms"]),
        updated_at_unix_ms=int(d["updated_at_unix_ms"]),
        steps=steps,
        output_bytes=d["output_bytes"],
        error=d["error"],
        args_bytes=d["args_bytes"],
        serialize=d["serialize"],
    )
    meta = (
        int(d["_future_object_id"]),
        int(d["_future_read_token"]),
        int(d["_future_write_token"]),
    )
    return st, meta


def _decode_run_status(raw: bytes) -> WorkflowRunStatus:
    return _decode_run_envelope(raw)[0]


_STEP_ERR_PAUSED = 1001
_STEP_ERR_CANCELLED = 1002
_CRON_LATEST_KEY = "__latest_cron_run_id__"


class _ActiveWorkflowContext:
    """Thread-safe execution context bound to a running `WorkflowRun` attempt."""

    def __init__(self, run: WorkflowRun, *, attempt: int) -> None:
        self.run = run
        self.attempt = int(attempt)
        self._lock = threading.Lock()
        self._step_counters: dict[str, int] = {}

    def next_step_key(self, step_name: str, explicit_key: str | None) -> str:
        if explicit_key is not None:
            k = explicit_key.strip()
            if not k:
                raise ValueError("step key must not be empty")
            return k
        with self._lock:
            n = self._step_counters.get(step_name, 0)
            self._step_counters[step_name] = n + 1
            return f"{step_name}#{n}"


_ACTIVE_WORKFLOW_CTX: ContextVar[_ActiveWorkflowContext | None] = ContextVar(
    "rvisor_active_workflow_ctx", default=None
)


class StepCall:
    """Async handle returned by `step.spawn(...)` inside a workflow fan-out."""

    def __init__(self, *, step_key: str, future_handle: FutureHandle, serialize: str = "pickle") -> None:
        self.step_key = step_key
        self.future = future_handle
        self._serialize = _validate_serialize(serialize)

    def get(self, *, timeout: float | None = 30.0) -> Any:
        try:
            raw = self.future.get(timeout=timeout)
        except FutureError as exc:
            if exc.error_code == _STEP_ERR_PAUSED:
                raise _WorkflowPausedSignal() from None
            if exc.error_code == _STEP_ERR_CANCELLED:
                raise _WorkflowCancelledSignal() from None
            raise
        return _decode_result_value(raw, self._serialize)

    def done(self) -> bool:
        return self.future.done()

    def __await__(self) -> Any:
        async def _wait() -> Any:
            try:
                raw = await self.future
            except FutureError as exc:
                if exc.error_code == _STEP_ERR_PAUSED:
                    raise _WorkflowPausedSignal() from None
                if exc.error_code == _STEP_ERR_CANCELLED:
                    raise _WorkflowCancelledSignal() from None
                raise
            return _decode_result_value(raw, self._serialize)

        return _wait().__await__()


class StepHandle:
    """Durable workflow step (`@rvisor.Step()` / `@app.step()`).

    Defaults to `schedule='spot'` per Issue #210. Inside a running workflow, each step
    commits its result atomically via CAS (first commit wins) and appends to the
    workflow's `Ring` journal; on replay/resume, committed steps return immediately
    without re-executing.
    """

    def __init__(
        self,
        fn: Callable[..., _T],
        *,
        name: str | None = None,
        app: Any = None,
        tier: TierLiteral | JobTier = "spot",
        within: float | None = None,
        runtime: RuntimeLiteral | JobRuntime = "rvisor",
        retry_policy: RetryPolicy | None = None,
        serialize: str = "pickle",
    ) -> None:
        resolved_tier, within_s = validate_tier(tier, within=within)
        self._fn = fn
        self._app = app
        self.name = name or getattr(fn, "__name__", "step")
        self.tier = resolved_tier
        self.within = within_s
        self.runtime = JobRuntime.coerce(runtime)
        self.retry_policy = retry_policy if retry_policy is not None else RetryPolicy()
        self.serialize = _validate_serialize(serialize)
        self.__name__ = getattr(fn, "__name__", self.name)
        self.__doc__ = getattr(fn, "__doc__", None)
        self.__wrapped__ = fn

    def local(self, *args: Any, **kwargs: Any) -> _T:
        return self._fn(*args, **kwargs)

    def _run_with_journal(
        self,
        ctx: _ActiveWorkflowContext,
        step_key: str,
        args: tuple[Any, ...],
        kwargs: dict[str, Any],
    ) -> Any:
        run = ctx.run
        # 1. Check current run state & committed step snapshot in one O(1) read.
        cur = run.status()
        if cur.state == "cancelled":
            raise _WorkflowCancelledSignal()
        if cur.state != "running" or cur.attempt != ctx.attempt:
            raise _WorkflowPausedSignal()
        existing = cur.steps.get(step_key)
        if existing is not None and existing.state == "completed":
            return existing.decode_result(self.serialize)

        # 2. Execute step with durable retry policy.
        attempts = 0
        last_exc: BaseException | None = None
        result: Any = None
        succeeded = False
        for attempt_idx in range(self.retry_policy.max_retries + 1):
            attempts = attempt_idx + 1
            # Re-check pause/cancel/attempt fence before each attempt.
            st_check = run.status()
            if st_check.state == "cancelled":
                raise _WorkflowCancelledSignal()
            if st_check.state != "running" or st_check.attempt != ctx.attempt:
                raise _WorkflowPausedSignal()
            if step_key in st_check.steps and st_check.steps[step_key].state == "completed":
                return st_check.steps[step_key].decode_result(self.serialize)
            try:
                result = self._fn(*args, **kwargs)
                succeeded = True
                break
            except (_WorkflowPausedSignal, _WorkflowCancelledSignal):
                raise
            except BaseException as exc:
                if isinstance(exc, (KeyboardInterrupt, SystemExit)):
                    raise
                last_exc = exc
                if attempt_idx < self.retry_policy.max_retries:
                    delay = self.retry_policy.delay_for_attempt(attempt_idx)
                    if delay > 0.0:
                        time.sleep(delay)

        if not succeeded:
            assert last_exc is not None
            run._commit_step_failure(
                step_key=step_key,
                step_name=self.name,
                attempt_count=attempts,
                error=f"{type(last_exc).__name__}: {last_exc}",
                expected_attempt=ctx.attempt,
            )
            raise last_exc

        # 3. Commit atomically via CAS (first commit wins, fenced on active attempt).
        res_bytes = _encode_result_value(result, self.serialize)
        winner_bytes = run._commit_step_result(
            step_key=step_key,
            step_name=self.name,
            attempt_count=attempts,
            result_bytes=res_bytes,
            expected_attempt=ctx.attempt,
        )
        return _decode_result_value(winner_bytes, self.serialize)

    def remote(self, *args: Any, key: str | None = None, **kwargs: Any) -> Any:
        ctx = _ACTIVE_WORKFLOW_CTX.get()
        if ctx is None:
            return self._fn(*args, **kwargs)
        step_key = ctx.next_step_key(self.name, key)
        return self._run_with_journal(ctx, step_key, args, kwargs)

    def __call__(self, *args: Any, key: str | None = None, **kwargs: Any) -> Any:
        return self.remote(*args, key=key, **kwargs)

    def spawn(self, *args: Any, key: str | None = None, **kwargs: Any) -> StepCall:
        """Spawn this step asynchronously for parallel workflow fan-out."""
        ctx = _ACTIVE_WORKFLOW_CTX.get()
        if ctx is None:
            raise RuntimeError("Step.spawn() must be called inside a running @Workflow")
        step_key = ctx.next_step_key(self.name, key)
        run = ctx.run
        f_kwargs: dict[str, Any] = {"codec": "bytes", "data_client": run._data_client}
        if run._workflow._app is not None:
            f_kwargs["app"] = run._workflow._app
        fut = Future(**f_kwargs)

        def _worker() -> None:
            try:
                val = self._run_with_journal(ctx, step_key, args, kwargs)
                try:
                    fut.result(_encode_result_value(val, self.serialize))
                except FutureResolvedError:
                    pass
            except _WorkflowPausedSignal:
                try:
                    fut.err("workflow run paused", error_code=_STEP_ERR_PAUSED)
                except FutureResolvedError:
                    pass
            except _WorkflowCancelledSignal:
                try:
                    fut.err("workflow run cancelled", error_code=_STEP_ERR_CANCELLED)
                except FutureResolvedError:
                    pass
            except BaseException as exc:
                if isinstance(exc, (KeyboardInterrupt, SystemExit)):
                    raise
                try:
                    fut.err(exc)
                except FutureResolvedError:
                    pass

        copied = copy_context()
        run._executor.submit(copied.run, _worker)
        return StepCall(step_key=step_key, future_handle=fut.read_handle(), serialize=self.serialize)


class WorkflowRun:
    """Handle to one execution of a `@Workflow`, backed by `rvisor-infra-data` (`Dict` + `Ring` + `Future`)."""

    def __init__(
        self,
        *,
        workflow: WorkflowHandle,
        run_id: str,
        summary_dict: Dict,
        journal_ring: Ring,
        data_client: DataClient,
        future_handle: FutureHandle,
        future_control: FutureControl,
    ) -> None:
        self._workflow = workflow
        self.run_id = run_id
        self._summary_dict = summary_dict
        self._journal_ring = journal_ring
        self._data_client = data_client
        self._future_handle = future_handle
        self._future_control = future_control
        self._executor = ThreadPoolExecutor(max_workers=8, thread_name_prefix=f"rvisor-wf-{run_id[:8]}")
        self._thread_lock = threading.Lock()
        self._runner_threads: list[threading.Thread] = []

    def status(self) -> WorkflowRunStatus:
        """Resolve complete workflow run + step graph state in **O(1)** (`1` `Dict.get` call)."""
        raw = self._summary_dict.get(self.run_id)
        if raw is None:
            raise KeyError(f"workflow run {self.run_id!r} not found")
        return _decode_run_status(raw)

    def _cas_update(
        self,
        mutator: Callable[[WorkflowRunStatus], tuple[WorkflowRunStatus | None, Any]],
        *,
        new_future_meta: Callable[[WorkflowRunStatus, tuple[int, int, int]], tuple[int, int, int]] | None = None,
    ) -> tuple[WorkflowRunStatus, Any]:
        """CAS retry loop on `summary_dict[run_id]` until committed or no-op."""
        for _ in range(64):
            raw = self._summary_dict.get(self.run_id)
            if raw is None:
                raise KeyError(f"workflow run {self.run_id!r} not found")
            cur, cur_meta = _decode_run_envelope(raw)
            updated, extra = mutator(cur)
            if updated is None:
                return cur, extra
            next_meta = cur_meta if new_future_meta is None else new_future_meta(cur, cur_meta)
            new_raw = _encode_run_envelope(updated, next_meta)
            cas_res = self._summary_dict.cas(self.run_id, expected=raw, new_value=new_raw)
            if cas_res.swapped:
                return updated, extra
        raise RuntimeError(f"CAS contention exceeded while updating workflow run {self.run_id}")

    def _commit_step_result(
        self,
        *,
        step_key: str,
        step_name: str,
        attempt_count: int,
        result_bytes: bytes,
        expected_attempt: int | None = None,
    ) -> bytes:
        """Atomically commit a step result via CAS (first commit wins) and append to `Ring`."""
        now_ms = int(time.time() * 1000)

        def mutate(cur: WorkflowRunStatus) -> tuple[WorkflowRunStatus | None, tuple[str, bytes]]:
            if cur.state == "cancelled":
                return None, ("cancelled", b"")
            if expected_attempt is not None and (cur.state != "running" or cur.attempt != expected_attempt):
                return None, ("paused", b"")
            existing = cur.steps.get(step_key)
            if existing is not None and existing.state == "completed" and existing.result_bytes is not None:
                # First commit wins: do NOT overwrite or double-record!
                return None, ("existing", existing.result_bytes)
            if expected_attempt is None and cur.state == "paused":
                return None, ("paused", b"")
            next_seq = max((s.journal_seq for s in cur.steps.values()), default=0) + 1
            new_steps = dict(cur.steps)
            new_steps[step_key] = StepRecord(
                step_key=step_key,
                step_name=step_name,
                state="completed",
                attempt_count=attempt_count,
                result_bytes=result_bytes,
                error=None,
                committed_at_unix_ms=now_ms,
                journal_seq=next_seq,
            )
            nxt = replace(cur, updated_at_unix_ms=now_ms, steps=new_steps)
            return nxt, ("committed", result_bytes)

        _, (outcome, winner_bytes) = self._cas_update(mutate)
        if outcome == "cancelled":
            raise _WorkflowCancelledSignal()
        if outcome == "paused":
            raise _WorkflowPausedSignal()
        if outcome == "committed":
            event = json.dumps(
                {
                    "run_id": self.run_id,
                    "step_key": step_key,
                    "step_name": step_name,
                    "state": "completed",
                    "attempt_count": attempt_count,
                    "committed_at_unix_ms": now_ms,
                    "payload_sha256": hashlib.sha256(winner_bytes).hexdigest(),
                }
            ).encode("utf-8")
            self._journal_ring.append(event)
        return winner_bytes

    def _commit_step_failure(
        self,
        *,
        step_key: str,
        step_name: str,
        attempt_count: int,
        error: str,
        expected_attempt: int | None = None,
    ) -> None:
        now_ms = int(time.time() * 1000)

        def mutate(cur: WorkflowRunStatus) -> tuple[WorkflowRunStatus | None, str]:
            if cur.state == "cancelled":
                return None, "cancelled"
            if expected_attempt is not None and (cur.state != "running" or cur.attempt != expected_attempt):
                return None, "paused"
            existing = cur.steps.get(step_key)
            if existing is not None and existing.state == "completed":
                return None, "noop"
            if expected_attempt is None and cur.state == "paused":
                return None, "paused"
            next_seq = max((s.journal_seq for s in cur.steps.values()), default=0) + 1
            new_steps = dict(cur.steps)
            new_steps[step_key] = StepRecord(
                step_key=step_key,
                step_name=step_name,
                state="failed",
                attempt_count=attempt_count,
                result_bytes=None,
                error=error,
                committed_at_unix_ms=now_ms,
                journal_seq=next_seq,
            )
            nxt = replace(cur, updated_at_unix_ms=now_ms, steps=new_steps)
            return nxt, "committed"

        _, outcome = self._cas_update(mutate)
        if outcome == "cancelled":
            raise _WorkflowCancelledSignal()
        if outcome == "paused":
            raise _WorkflowPausedSignal()
        if outcome == "committed":
            event = json.dumps(
                {
                    "run_id": self.run_id,
                    "step_key": step_key,
                    "step_name": step_name,
                    "state": "failed",
                    "attempt_count": attempt_count,
                    "error": error,
                    "committed_at_unix_ms": now_ms,
                }
            ).encode("utf-8")
            self._journal_ring.append(event)

    def _launch_body(self, expected_attempt: int) -> None:
        # Capture caller ContextVars (including active `_AppRunFrame`) and the attempt's
        # own FutureControl so stale attempts can never escape frames or resolve newer attempts.
        caller_ctx = copy_context()
        attempt_future_ctrl = self._future_control

        def _target() -> None:
            ctx = _ActiveWorkflowContext(self, attempt=expected_attempt)
            token = _ACTIVE_WORKFLOW_CTX.set(ctx)
            try:
                cur = self.status()
                if cur.state != "running" or cur.attempt != expected_attempt:
                    return
                args, kwargs = _decode_call_args(cur.args_bytes, cur.serialize)
                out = self._workflow._fn(*args, **kwargs)
                out_bytes = _encode_result_value(out, cur.serialize)
                now_ms = int(time.time() * 1000)

                def finish_ok(st: WorkflowRunStatus) -> tuple[WorkflowRunStatus | None, bool]:
                    if st.state != "running" or st.attempt != expected_attempt:
                        return None, False
                    return (
                        replace(
                            st,
                            state="completed",
                            updated_at_unix_ms=now_ms,
                            output_bytes=out_bytes,
                            error=None,
                        ),
                        True,
                    )

                _, swapped = self._cas_update(finish_ok)
                if swapped:
                    try:
                        attempt_future_ctrl.result(out_bytes)
                    except FutureResolvedError:
                        pass
            except _WorkflowPausedSignal:
                return
            except _WorkflowCancelledSignal:
                try:
                    attempt_future_ctrl.err("workflow run cancelled")
                except FutureResolvedError:
                    pass
            except BaseException as exc:
                if isinstance(exc, (KeyboardInterrupt, SystemExit)):
                    raise
                err_text = f"{type(exc).__name__}: {exc}"
                now_ms = int(time.time() * 1000)

                def finish_err(st: WorkflowRunStatus) -> tuple[WorkflowRunStatus | None, bool]:
                    if st.state != "running" or st.attempt != expected_attempt:
                        return None, False
                    return (
                        replace(
                            st,
                            state="failed",
                            updated_at_unix_ms=now_ms,
                            output_bytes=None,
                            error=err_text,
                        ),
                        True,
                    )

                _, swapped = self._cas_update(finish_err)
                if swapped:
                    try:
                        attempt_future_ctrl.err(exc)
                    except FutureResolvedError:
                        pass
            finally:
                _ACTIVE_WORKFLOW_CTX.reset(token)

        t = threading.Thread(
            target=caller_ctx.run,
            args=(_target,),
            name=f"rvisor-wf-run-{self.run_id[:8]}-a{expected_attempt}",
            daemon=True,
        )
        with self._thread_lock:
            self._runner_threads = [th for th in self._runner_threads if th.is_alive()]
            self._runner_threads.append(t)
        t.start()

    def get(self, *, timeout: float | None = 30.0) -> Any:
        """Block until the workflow run finishes and return its decoded output (or raise `FutureError`)."""
        raw = self._future_handle.get(timeout=timeout)
        st = self.status()
        return _decode_result_value(raw, st.serialize)

    def wait(self, *, timeout: float | None = 30.0) -> WorkflowRunStatus:
        """Block until the workflow run finishes and return its final `WorkflowRunStatus`."""
        try:
            self._future_handle.get(timeout=timeout)
        except FutureError:
            pass
        return self.status()

    def pause(self) -> WorkflowRunStatus:
        """Pause the workflow run at the next step boundary without losing committed steps."""
        now_ms = int(time.time() * 1000)

        def mutate(st: WorkflowRunStatus) -> tuple[WorkflowRunStatus | None, None]:
            if st.state in ("completed", "failed", "cancelled", "paused"):
                return None, None
            return replace(st, state="paused", updated_at_unix_ms=now_ms), None

        updated, _ = self._cas_update(mutate)
        return updated

    def resume(self) -> WorkflowRunStatus:
        """Resume a paused (or failed) workflow run, carrying all committed step results forward."""
        now_ms = int(time.time() * 1000)
        allocated: Future | None = None

        def mutate(st: WorkflowRunStatus) -> tuple[WorkflowRunStatus | None, tuple[bool, Future | None]]:
            nonlocal allocated
            if st.state not in ("paused", "failed"):
                return None, (False, None)
            used_alloc: Future | None = None
            if st.state == "failed":
                if allocated is None:
                    f_kwargs: dict[str, Any] = {"codec": "bytes", "data_client": self._data_client}
                    if self._workflow._app is not None:
                        f_kwargs["app"] = self._workflow._app
                    allocated = Future(**f_kwargs)
                used_alloc = allocated
            return (
                replace(
                    st,
                    state="running",
                    attempt=st.attempt + 1,
                    updated_at_unix_ms=now_ms,
                    output_bytes=None,
                    error=None,
                ),
                (True, used_alloc),
            )

        def update_meta(cur: WorkflowRunStatus, cur_meta: tuple[int, int, int]) -> tuple[int, int, int]:
            if cur.state == "failed" and allocated is not None:
                return (allocated.object_id, allocated.read_token, allocated.write_token)
            return cur_meta

        updated, (restarted, new_fut) = self._cas_update(mutate, new_future_meta=update_meta)
        if restarted:
            if new_fut is not None:
                self._future_handle = new_fut.read_handle()
                self._future_control = new_fut._control
            self._launch_body(updated.attempt)
        return updated

    def fork(
        self,
        *,
        from_step: str | None = None,
        args: tuple[Any, ...] | None = None,
        kwargs: Mapping[str, Any] | None = None,
        run_id: str | None = None,
    ) -> WorkflowRun:
        """Fork this run into a new `WorkflowRun`, carrying committed step results forward.

        If `from_step` is provided, only committed steps up to and including `from_step`
        (ordered by `journal_seq`) are copied; otherwise all committed steps are copied.
        """
        cur = self.status()
        ordered = sorted(
            (s for s in cur.steps.values() if s.state == "completed"),
            key=lambda s: s.journal_seq,
        )
        copied_steps: dict[str, StepRecord] = {}
        found_cutoff = from_step is None
        for rec in ordered:
            copied_steps[rec.step_key] = rec
            if from_step is not None and rec.step_key == from_step:
                found_cutoff = True
                break
        if not found_cutoff:
            raise KeyError(f"step {from_step!r} not found among completed steps of run {self.run_id!r}")

        new_args_bytes = (
            cur.args_bytes
            if (args is None and kwargs is None)
            else _encode_call_args(args or (), dict(kwargs or {}), cur.serialize)
        )
        return self._workflow._start_with_initial_steps(
            args_bytes=new_args_bytes,
            tier=cur.tier,
            within=cur.within_s,
            run_id=run_id,
            parent_run_id=self.run_id,
            firing_id=None,
            initial_steps=copied_steps,
            data_client=self._data_client,
        )

    def cancel(self) -> WorkflowRunStatus:
        """Cancel this workflow run and resolve its completion future as cancelled."""
        now_ms = int(time.time() * 1000)

        def mutate(st: WorkflowRunStatus) -> tuple[WorkflowRunStatus | None, bool]:
            if st.state in ("completed", "failed", "cancelled"):
                return None, False
            return (
                replace(
                    st,
                    state="cancelled",
                    updated_at_unix_ms=now_ms,
                    output_bytes=None,
                    error="workflow run cancelled",
                ),
                True,
            )

        updated, cancelled = self._cas_update(mutate)
        if cancelled:
            try:
                self._future_control.err("workflow run cancelled")
            except FutureResolvedError:
                pass
        return updated

    def close(self) -> None:
        with self._thread_lock:
            threads = list(self._runner_threads)
            self._runner_threads.clear()
        cur_thread = threading.current_thread()
        for t in threads:
            if t is not cur_thread:
                t.join(timeout=2.0)
        self._executor.shutdown(wait=False, cancel_futures=True)


class WorkflowHandle:
    """Durable workflow definition (`@rvisor.Workflow()` ephemeral or `@app.workflow()` deployed)."""

    def __init__(
        self,
        fn: Callable[..., _T],
        *,
        name: str | None = None,
        app: Any = None,
        tier: TierLiteral | JobTier = "spot",
        within: float | None = None,
        runtime: RuntimeLiteral | JobRuntime = "rvisor",
        schedule: Cron | None = None,
        serialize: str = "pickle",
    ) -> None:
        resolved_tier, within_s = validate_tier(tier, within=within)
        if schedule is not None and not isinstance(schedule, Cron):
            raise TypeError(f"schedule must be a Cron instance, got {type(schedule).__name__}")
        self._fn = fn
        self._app = app
        self.ephemeral = app is None
        self.name = name or getattr(fn, "__name__", "workflow")
        self.qualified_name = f"{app.name}.{self.name}" if app is not None else self.name
        self.tier = resolved_tier
        self.within = within_s
        self.runtime = JobRuntime.coerce(runtime)
        self.schedule = schedule
        self.serialize = _validate_serialize(serialize)
        self.__name__ = getattr(fn, "__name__", self.name)
        self.__doc__ = getattr(fn, "__doc__", None)
        self.__wrapped__ = fn

        self._lock = threading.Lock()
        self._stores: dict[tuple[int, int], tuple[Dict, Ring, Dict]] = {}
        self._runs: dict[str, WorkflowRun] = {}
        self._runs_by_key: dict[tuple[int, int], list[str]] = {}

    def _get_stores(
        self,
        data_client: DataClient | None = None,
    ) -> tuple[Dict, Ring, Dict, DataClient, tuple[int, int]]:
        dc = data_client if data_client is not None else get_default_data_client(app=self._app)
        frame = _get_active_app_frame()
        frame_key = id(frame) if (frame is not None and (self._app is None or frame.app is self._app)) else 0
        key = (id(dc), frame_key)
        with self._lock:
            pair = self._stores.get(key)
            if pair is None:
                common: dict[str, Any] = {"codec": "bytes", "data_client": dc}
                if self._app is not None:
                    common["app"] = self._app
                summary_name = None if self.ephemeral else f"wfs:{self.qualified_name}"
                journal_name = None if self.ephemeral else f"wfj:{self.qualified_name}"
                cron_name = None if self.ephemeral else f"wfc:{self.qualified_name}"
                summary_dict = Dict(summary_name, **common)
                journal_ring = Ring(journal_name, **common)
                cron_dict = Dict(cron_name, **common)
                pair = (summary_dict, journal_ring, cron_dict)
                self._stores[key] = pair
                if frame is not None and (self._app is None or frame.app is self._app):
                    def _cleanup_stores(cache_key: tuple[int, int] = key) -> None:
                        self.close_runs(_cache_key=cache_key, cancel_ephemeral=True)
                        with self._lock:
                            self._stores.pop(cache_key, None)

                    frame.register_cleanup(_cleanup_stores)
            return pair[0], pair[1], pair[2], dc, key

    def close_runs(
        self,
        *,
        _cache_key: tuple[int, int] | None = None,
        cancel_ephemeral: bool = False,
    ) -> None:
        runs: list[WorkflowRun] = []
        with self._lock:
            if _cache_key is not None:
                rids = self._runs_by_key.pop(_cache_key, [])
                for rid in rids:
                    r = self._runs.pop(rid, None)
                    if r is not None:
                        runs.append(r)
            else:
                runs.extend(self._runs.values())
                self._runs.clear()
                self._runs_by_key.clear()
        for r in runs:
            if cancel_ephemeral and self.ephemeral:
                try:
                    r.cancel()
                except (KeyError, RvisorError):
                    pass
            r.close()

    def _register_run(self, cache_key: tuple[int, int], run: WorkflowRun) -> None:
        with self._lock:
            self._runs[run.run_id] = run
            self._runs_by_key.setdefault(cache_key, []).append(run.run_id)

    def _reattach_run(
        self,
        run_id: str,
        *,
        summary_dict: Dict,
        journal_ring: Ring,
        dc: DataClient,
        cache_key: tuple[int, int],
    ) -> WorkflowRun | None:
        with self._lock:
            existing = self._runs.get(run_id)
        if existing is not None:
            return existing
        raw = summary_dict.get(run_id)
        if raw is None:
            return None
        st, (f_oid, f_rtok, f_wtok) = _decode_run_envelope(raw)
        handle = FutureHandle(
            object_id=f_oid,
            read_token=f_rtok,
            codec="bytes",
            data_client=dc,
        )
        ctrl = FutureControl(
            client=dc,
            object_id=f_oid,
            write_token=f_wtok,
            codec="bytes",
        )
        run = WorkflowRun(
            workflow=self,
            run_id=run_id,
            summary_dict=summary_dict,
            journal_ring=journal_ring,
            data_client=dc,
            future_handle=handle,
            future_control=ctrl,
        )
        self._register_run(cache_key, run)
        return run

    def _create_run_record(
        self,
        *,
        args_bytes: bytes,
        tier: str | JobTier,
        within: float | None,
        run_id: str | None,
        parent_run_id: str | None,
        firing_id: str | None,
        initial_steps: Mapping[str, StepRecord],
        initial_state: str,
        data_client: DataClient | None = None,
    ) -> tuple[WorkflowRun, tuple[int, int]]:
        resolved_tier, within_s = validate_tier(tier, within=within)
        summary_dict, journal_ring, _, dc, cache_key = self._get_stores(data_client=data_client)
        rid = run_id or f"run-{secrets.token_hex(8)}"
        f_kwargs: dict[str, Any] = {"codec": "bytes", "data_client": dc}
        if self._app is not None:
            f_kwargs["app"] = self._app
        fut = Future(**f_kwargs)
        now_ms = int(time.time() * 1000)
        init_status = WorkflowRunStatus(
            run_id=rid,
            workflow_name=self.qualified_name,
            app_name=self._app.name if self._app is not None else None,
            state=initial_state,
            tier=resolved_tier.value,
            within_s=within_s,
            runtime=self.runtime.value,
            attempt=1,
            parent_run_id=parent_run_id,
            firing_id=firing_id,
            created_at_unix_ms=now_ms,
            updated_at_unix_ms=now_ms,
            steps=dict(initial_steps),
            output_bytes=None,
            error=None,
            args_bytes=args_bytes,
            serialize=self.serialize,
        )
        meta = (fut.object_id, fut.read_token, fut.write_token)
        cas_res = summary_dict.cas(
            rid, expected=ABSENT, new_value=_encode_run_envelope(init_status, meta)
        )
        if not cas_res.swapped:
            try:
                fut.destroy()
            except RvisorError:
                pass
            raise ValueError(f"workflow run_id {rid!r} already exists")

        run = WorkflowRun(
            workflow=self,
            run_id=rid,
            summary_dict=summary_dict,
            journal_ring=journal_ring,
            data_client=dc,
            future_handle=fut.read_handle(),
            future_control=fut._control,
        )
        return run, cache_key

    def _start_with_initial_steps(
        self,
        *,
        args_bytes: bytes,
        tier: str | JobTier,
        within: float | None,
        run_id: str | None,
        parent_run_id: str | None,
        firing_id: str | None,
        initial_steps: Mapping[str, StepRecord],
        data_client: DataClient | None = None,
        start_paused: bool = False,
    ) -> WorkflowRun:
        run, cache_key = self._create_run_record(
            args_bytes=args_bytes,
            tier=tier,
            within=within,
            run_id=run_id,
            parent_run_id=parent_run_id,
            firing_id=firing_id,
            initial_steps=initial_steps,
            initial_state="paused" if start_paused else "running",
            data_client=data_client,
        )
        self._register_run(cache_key, run)
        if not start_paused:
            run._launch_body(1)
        return run

    def start(
        self,
        *args: Any,
        tier: TierLiteral | JobTier | None = None,
        within: float | None = None,
        run_id: str | None = None,
        firing_id: str | None = None,
        start_paused: bool = False,
        _data_client: DataClient | None = None,
        **kwargs: Any,
    ) -> WorkflowRun:
        """Start a new durable `WorkflowRun` (defaults to `tier='spot'`)."""
        args_bytes = _encode_call_args(args, kwargs, self.serialize)
        return self._start_with_initial_steps(
            args_bytes=args_bytes,
            tier=self.tier if tier is None else tier,
            within=self.within if within is None else within,
            run_id=run_id,
            parent_run_id=None,
            firing_id=firing_id,
            initial_steps={},
            data_client=_data_client,
            start_paused=start_paused,
        )

    def get_run_status(
        self,
        run_id: str,
        *,
        data_client: DataClient | None = None,
    ) -> WorkflowRunStatus:
        """Resolve any run's complete status in **O(1)** (`1` `Dict.get` call)."""
        summary_dict, _, _, _, _ = self._get_stores(data_client=data_client)
        raw = summary_dict.get(run_id)
        if raw is None:
            raise KeyError(f"workflow run {run_id!r} not found")
        return _decode_run_status(raw)

    def read_journal(
        self,
        *,
        limit: int = 1024,
        data_client: DataClient | None = None,
    ) -> list[dict[str, Any]]:
        """Read step commit events from the workflow's append-only `Ring` journal."""
        _, journal_ring, _, _, _ = self._get_stores(data_client=data_client)
        reader_id = f"inspect-{secrets.token_hex(6)}"
        journal_ring.seek_earliest(reader=reader_id)
        entries = journal_ring.read(reader=reader_id, max_items=limit, timeout=0.0)
        return [json.loads(e.value.decode("utf-8")) for e in entries]

    def trigger_cron(
        self,
        scheduled_unix_sec: int,
        *args: Any,
        tier: TierLiteral | JobTier | None = None,
        within: float | None = None,
        _data_client: DataClient | None = None,
        **kwargs: Any,
    ) -> WorkflowRun:
        """Fire this workflow's `Cron` schedule for `scheduled_unix_sec`."""
        if self.schedule is None:
            raise ValueError(f"workflow {self.qualified_name!r} has no Cron schedule configured")
        eff_tier = self.tier if tier is None else tier
        eff_within = self.within if within is None else within
        validate_tier(eff_tier, within=eff_within)
        args_bytes = _encode_call_args(args, kwargs, self.serialize)

        summary_dict, journal_ring, cron_dict, dc, cache_key = self._get_stores(
            data_client=_data_client
        )
        fid = self.schedule.firing_id(self.qualified_name, int(scheduled_unix_sec))
        candidate_run_id = f"run-{secrets.token_hex(8)}"

        # Persist the candidate run record in `summary_dict` BEFORE publishing `candidate_run_id`
        # into `cron_dict[fid]` so a concurrent CAS loser can always reattach cleanly.
        candidate_run, cache_key = self._create_run_record(
            args_bytes=args_bytes,
            tier=eff_tier,
            within=eff_within,
            run_id=candidate_run_id,
            parent_run_id=None,
            firing_id=fid,
            initial_steps={},
            initial_state="pending",
            data_client=dc,
        )

        if self.schedule.at_least_once:
            cas_res = cron_dict.cas(
                fid,
                expected=ABSENT,
                new_value=candidate_run_id.encode("utf-8"),
            )
            if not cas_res.swapped:
                # Discard unused candidate record + completion future.
                try:
                    summary_dict.delete_key(candidate_run_id)
                except RvisorError:
                    pass
                try:
                    candidate_run._future_control.delete()
                except RvisorError:
                    pass
                candidate_run.close()
                existing_rid_b = cas_res.current if cas_res.present else cron_dict.get(fid)
                if existing_rid_b is None:
                    raise RuntimeError(f"cron slot {fid!r} vanished during CAS dedup")
                existing_rid = existing_rid_b.decode("utf-8")
                attached = self._reattach_run(
                    existing_rid,
                    summary_dict=summary_dict,
                    journal_ring=journal_ring,
                    dc=dc,
                    cache_key=cache_key,
                )
                if attached is None:
                    raise KeyError(f"workflow run {existing_rid!r} not found")
                return attached

        if self.schedule.cancel_existing_run:
            prev_rid_b = cron_dict.get(_CRON_LATEST_KEY)
            if prev_rid_b is not None:
                prev_rid = prev_rid_b.decode("utf-8")
                if prev_rid and prev_rid != candidate_run_id:
                    prev_run = self._reattach_run(
                        prev_rid,
                        summary_dict=summary_dict,
                        journal_ring=journal_ring,
                        dc=dc,
                        cache_key=cache_key,
                    )
                    if prev_run is not None:
                        prev_st = prev_run.status()
                        if prev_st.state in ("pending", "running", "paused"):
                            prev_run.cancel()

        cron_dict.put(_CRON_LATEST_KEY, candidate_run_id.encode("utf-8"))

        now_ms = int(time.time() * 1000)

        def activate(st: WorkflowRunStatus) -> tuple[WorkflowRunStatus | None, bool]:
            if st.state != "pending":
                return None, False
            return replace(st, state="running", updated_at_unix_ms=now_ms), True

        updated, activated = candidate_run._cas_update(activate)
        self._register_run(cache_key, candidate_run)
        if activated:
            candidate_run._launch_body(updated.attempt)
        return candidate_run

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        """Start and wait for the workflow run synchronously, returning its decoded output."""
        run = self.start(*args, **kwargs)
        return run.get()


# ---------------------------------------------------------------------------
# Top-Level Ephemeral Decorators (`@rvisor.Function`, `@rvisor.Workflow`,
# `@rvisor.Step`, `@rvisor.Server`) & Active Frame Hook
# ---------------------------------------------------------------------------

_APP_FRAME_GETTER: Callable[[], Any] | None = None


def _register_compute_frame_getter(getter: Callable[[], Any]) -> None:
    global _APP_FRAME_GETTER
    _APP_FRAME_GETTER = getter


def _get_active_app_frame() -> Any:
    return _APP_FRAME_GETTER() if _APP_FRAME_GETTER is not None else None


def Function(
    fn: Callable[..., _T] | None = None,
    *,
    name: str | None = None,
    app: Any = None,
    tier: TierLiteral | JobTier = "spot",
    within: float | None = None,
    runtime: RuntimeLiteral | JobRuntime = "rvisor",
    image: Any = None,
    schedule: Cron | None = None,
    serialize: str = "pickle",
    cpu_millis: int = 1000,
    memory_mib: int = 512,
    auto_worker: bool = True,
    worker_concurrency: int = 4,
) -> Any:
    """Define a function (`@rvisor.Function()` = ephemeral; `@app.function()` = deployed)."""

    def decorator(func: Callable[..., _T]) -> FunctionHandle:
        return FunctionHandle(
            func,
            name=name,
            app=app,
            tier=tier,
            within=within,
            runtime=runtime,
            image=image,
            schedule=schedule,
            serialize=serialize,
            cpu_millis=cpu_millis,
            memory_mib=memory_mib,
            auto_worker=auto_worker,
            worker_concurrency=worker_concurrency,
        )

    if fn is not None:
        return decorator(fn)
    return decorator


def Step(
    fn: Callable[..., _T] | None = None,
    *,
    name: str | None = None,
    app: Any = None,
    tier: TierLiteral | JobTier = "spot",
    within: float | None = None,
    runtime: RuntimeLiteral | JobRuntime = "rvisor",
    retry_policy: RetryPolicy | None = None,
    serialize: str = "pickle",
) -> Any:
    """Define a durable workflow step (`@rvisor.Step()` or `@app.step()`)."""

    def decorator(func: Callable[..., _T]) -> StepHandle:
        return StepHandle(
            func,
            name=name,
            app=app,
            tier=tier,
            within=within,
            runtime=runtime,
            retry_policy=retry_policy,
            serialize=serialize,
        )

    if fn is not None:
        return decorator(fn)
    return decorator


def Workflow(
    fn: Callable[..., _T] | None = None,
    *,
    name: str | None = None,
    app: Any = None,
    tier: TierLiteral | JobTier = "spot",
    within: float | None = None,
    runtime: RuntimeLiteral | JobRuntime = "rvisor",
    schedule: Cron | None = None,
    serialize: str = "pickle",
) -> Any:
    """Define a durable workflow (`@rvisor.Workflow()` = ephemeral; `@app.workflow()` = deployed)."""

    def decorator(func: Callable[..., _T]) -> WorkflowHandle:
        return WorkflowHandle(
            func,
            name=name,
            app=app,
            tier=tier,
            within=within,
            runtime=runtime,
            schedule=schedule,
            serialize=serialize,
        )

    if fn is not None:
        return decorator(fn)
    return decorator


def Server(
    fn: Callable[..., _T] | None = None,
    *,
    port: int = 8080,
    name: str | None = None,
    app: Any = None,
    balancing: str | BalancingPolicy = BalancingPolicy.LEAST_IN_FLIGHT,
    hash_key_source: str | None = None,
    load_factor_pct: int = 125,
    exposure: str | ExposureMode = ExposureMode.SHARED_PROXY,
    per_request_router: bool = True,
    drain_timeout: float = 30.0,
    scale_from_zero: ScaleFromZeroConfig | None = None,
    auth: AuthModeLiteral | AuthMode = "public",
    min_replicas: int = 0,
    max_replicas: int = 16,
    target_in_flight: int = 32,
    tier: TierLiteral | JobTier = "on-demand",
    runtime: RuntimeLiteral | JobRuntime = "rvisor",
    image: Any = None,
    cpu_millis: int = 1000,
    memory_mib: int = 512,
) -> Any:
    """Thin SDK spelling for a long-lived service replica pool."""

    def decorator(func: Callable[..., _T]) -> ServiceHandle:
        spec = ServiceSpec(
            name=name or getattr(func, "__name__", "service"),
            port=port,
            app_name=app.name if app is not None else None,
            ephemeral=app is None,
            balancing_policy=BalancingPolicy.coerce(balancing),
            hash_key_source=hash_key_source,
            load_factor_pct=load_factor_pct,
            exposure_mode=ExposureMode.coerce(exposure),
            per_request_router=per_request_router,
            drain_timeout=drain_timeout,
            scale_from_zero=scale_from_zero or ScaleFromZeroConfig(),
            auth_mode=AuthMode.coerce(auth),
            min_replicas=min_replicas,
            max_replicas=max_replicas,
            target_in_flight=target_in_flight,
            tier=JobTier.coerce(tier),
            runtime=JobRuntime.coerce(runtime),
            image=image,
            cpu_millis=cpu_millis,
            memory_mib=memory_mib,
        )
        return ServiceHandle(func, spec)

    if fn is not None:
        return decorator(fn)
    return decorator
