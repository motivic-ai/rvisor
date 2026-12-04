"""Standalone warm-pool `@cls` / `ClsRuntime` and `ServerTemplate.pool()` variant routing.

Provides:
- Guest lifecycle event parsing (`/run/rvisor/events`), readiness signaling
  (`/run/rvisor/ready`), and graceful exit integration with `rvisor.guest`.
- Zero-metaclass `@cls`, `@method`, `@on_init`, `@on_restore`, and `@on_exit`
  decorators so user classes remain directly instantiable in local unit tests.
- `ClsRuntime` in-guest multi-method warm-pool dispatcher with lifecycle hook
  orchestration (`cold_boot`, `restore`, `clone`, `fork`, and `on_exit(reason)`).
- `ServerTemplate`, `ServerVariantPool`, `VariantRule`, and `VariantRoutingConfig`
  with exact parity to `crates/rvisor-infra-edge/src/service_router/variant.rs`
  and `GET /v1/ingress/lookup`.
"""

from __future__ import annotations

import copy
import inspect
import os
import re
import signal
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Iterable, Literal, Mapping, Sequence, TypeVar
from urllib.parse import urlsplit, urlunsplit

from rvisor.guest import (
    DEFAULT_GUEST_DIR,
    OnExitHandle,
    on_exit as register_guest_on_exit,
)

LifecycleOrigin = Literal["cold_boot", "restore", "clone", "fork"]
VariantRuleKind = Literal["header_exact", "header_dispatch", "path_prefix"]

DEFAULT_EVENTS_PATH = f"{DEFAULT_GUEST_DIR}/events"
DEFAULT_READY_PATH = f"{DEFAULT_GUEST_DIR}/ready"
DEFAULT_MAINTENANCE_PATH = f"{DEFAULT_GUEST_DIR}/maintenance"

_RVISOR_METHOD_ATTR = "__rvisor_method__"
_RVISOR_HOOK_ATTR = "__rvisor_hook__"

_VARIANT_NAME_RE = re.compile(r"\A[A-Za-z0-9._-]{1,64}\Z")
# RFC 7230 HTTP header token characters (matches `http::header::HeaderName`).
_HEADER_NAME_RE = re.compile(r"\A[A-Za-z0-9!#$%&'*+\-.^_`|~]+\Z")
_ASCII_WS_RE = re.compile(r"[ \t\r\n\f]+")

_F = TypeVar("_F", bound=Callable[..., Any])
_T = TypeVar("_T")


# ---------------------------------------------------------------------------
# 1. Lifecycle Origins & Guest Events
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class GuestEvents:
    """Monotonic lifecycle event counters read from ``/run/rvisor/events``."""

    resumes: int = 0
    clones: int = 0
    forks: int = 0
    maintenance: int = 0


_EVENT_KEY_MAP: dict[str, str] = {
    "resumes": "resumes",
    "resumed": "resumes",
    "clones": "clones",
    "cloned": "clones",
    "forks": "forks",
    "forked": "forks",
    "maintenance": "maintenance",
}


def parse_guest_events(text: str) -> GuestEvents:
    """Parse ``/run/rvisor/events`` content into a :class:`GuestEvents` snapshot.

    Supports both ``key=value`` lines (e.g. ``resumes=1``, ``clones=2``,
    ``forks=0``) and guestfs / cgroup-v2 ``<key> <value>`` lines (e.g.
    ``resumed 1``, ``cloned 2``, ``maintenance 0``). Unknown valid counters are
    ignored for forward compatibility; malformed lines or duplicate canonical
    keys raise ``ValueError``.
    """
    counters: dict[str, int] = {
        "resumes": 0,
        "clones": 0,
        "forks": 0,
        "maintenance": 0,
    }
    seen_canonical: set[str] = set()

    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.strip(" \t\r\n\f")
        if not line:
            continue

        if "=" in line and not any(ch in line for ch in (" ", "\t")):
            key, sep, raw_val = line.partition("=")
            if not sep or not key or not raw_val or "=" in raw_val:
                raise ValueError(
                    f"line {line_no}: malformed guest event entry {raw_line!r}"
                )
        else:
            parts = [tok for tok in _ASCII_WS_RE.split(line) if tok]
            if len(parts) != 2:
                raise ValueError(
                    f"line {line_no}: expected `<key> <value>` or `<key>=<value>`, "
                    f"got {raw_line!r}"
                )
            key, raw_val = parts[0], parts[1]

        if not (raw_val.isascii() and raw_val.isdigit()):
            raise ValueError(
                f"line {line_no}: invalid unsigned integer {raw_val!r} for key {key!r}"
            )
        value = int(raw_val)

        canonical = _EVENT_KEY_MAP.get(key)
        if canonical is None:
            continue
        if canonical in seen_canonical:
            raise ValueError(f"line {line_no}: duplicate guest event key {key!r}")
        seen_canonical.add(canonical)
        counters[canonical] = value

    return GuestEvents(
        resumes=counters["resumes"],
        clones=counters["clones"],
        forks=counters["forks"],
        maintenance=counters["maintenance"],
    )


def read_guest_events(path: str | Path = DEFAULT_EVENTS_PATH) -> GuestEvents:
    """Read and parse ``/run/rvisor/events``, returning zeroed counters if absent."""
    events_path = Path(path)
    try:
        raw = events_path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return GuestEvents()
    return parse_guest_events(raw)


def detect_restore_origin(
    prev: GuestEvents,
    curr: GuestEvents,
) -> LifecycleOrigin | None:
    """Return the lifecycle origin that advanced between ``prev`` and ``curr``.

    Checks ``forks``, then ``clones``, then ``resumes``. Returns ``None`` when
    none of those counters advanced.
    """
    if curr.forks > prev.forks:
        return "fork"
    if curr.clones > prev.clones:
        return "clone"
    if curr.resumes > prev.resumes:
        return "restore"
    return None


def signal_guest_ready(path: str | Path = DEFAULT_READY_PATH) -> bool:
    """Write ``/run/rvisor/ready`` to notify the warden that init is complete.

    Returns ``False`` when the parent directory does not exist (for example when
    running locally outside a guest sandbox). Uses atomic temp-file replacement
    on regular filesystems and falls back to direct writes for virtual guestfs
    attribute files that do not support ``rename``.
    """
    ready_path = Path(path)
    parent = ready_path.parent
    if not parent.is_dir():
        return False

    tmp_path: Path | None = None
    try:
        fd, tmp_name = tempfile.mkstemp(prefix=".ready.", dir=str(parent))
        tmp_path = Path(tmp_name)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as handle:
                handle.write("1\n")
                handle.flush()
            os.replace(tmp_path, ready_path)
            tmp_path = None
            return True
        except OSError:
            if tmp_path is not None:
                try:
                    tmp_path.unlink(missing_ok=True)
                except OSError:
                    pass
                tmp_path = None
    except OSError:
        pass

    # Fallback for virtual guestfs attribute files where mkstemp/rename is unsupported.
    try:
        ready_path.write_text("1\n", encoding="utf-8")
        return True
    except OSError:
        return False


@dataclass(frozen=True)
class LifecycleContext:
    """Snapshot of the current sandbox lifecycle state."""

    origin: LifecycleOrigin
    job_id: str = ""
    variant: str | None = None
    events: GuestEvents = field(default_factory=GuestEvents)


# ---------------------------------------------------------------------------
# 2. Validation Helpers
# ---------------------------------------------------------------------------


def validate_variant_name(name: str) -> str:
    """Validate a variant name: non-empty ASCII ``[A-Za-z0-9._-]``, <= 64 chars."""
    if not isinstance(name, str) or not _VARIANT_NAME_RE.match(name):
        raise ValueError(
            f"invalid variant name {name!r}: must be 1..64 ASCII characters in [A-Za-z0-9._-]"
        )
    return name


def _validate_header_name(name: str) -> str:
    if not isinstance(name, str) or not name or not _HEADER_NAME_RE.match(name):
        raise ValueError(f"invalid variant rule header_name {name!r}")
    return name


def _normalize_and_validate_prefix(raw: str) -> str:
    if not isinstance(raw, str) or not raw or not raw.startswith("/"):
        raise ValueError(
            f"variant path prefix {raw!r} must be non-empty and start with '/'"
        )
    if any(
        ch in ("?", "#") or ord(ch) < 0x20 or ord(ch) == 0x7F or ch in (" ", "\t", "\r", "\n", "\x0b", "\x0c")
        for ch in raw
    ):
        raise ValueError(
            f"variant path prefix {raw!r} must not contain '?', '#', whitespace, or control characters"
        )
    if "//" in raw:
        raise ValueError(
            f"variant path prefix {raw!r} must not contain empty '//' segments"
        )
    if any(seg == ".." for seg in raw.split("/")):
        raise ValueError(
            f"variant path prefix {raw!r} must not contain '..' segments"
        )
    if raw == "/":
        return "/"
    return raw.rstrip("/")


def _validate_port(port: int | None, label: str = "port") -> int | None:
    if port is None:
        return None
    if isinstance(port, bool) or not isinstance(port, int) or not (1 <= port <= 65535):
        raise ValueError(f"{label} must be an integer in 1..65535, got {port!r}")
    return port


def _validate_replica_bounds(min_replicas: int, max_replicas: int) -> None:
    if isinstance(min_replicas, bool) or not isinstance(min_replicas, int) or min_replicas < 0:
        raise ValueError(f"min_replicas must be a non-negative integer, got {min_replicas!r}")
    if isinstance(max_replicas, bool) or not isinstance(max_replicas, int) or max_replicas < 1:
        raise ValueError(f"max_replicas must be an integer >= 1, got {max_replicas!r}")
    if min_replicas > max_replicas:
        raise ValueError(
            f"min_replicas ({min_replicas}) cannot exceed max_replicas ({max_replicas})"
        )


def _merge_env(
    base: Mapping[str, str] | None,
    override: Mapping[str, str] | None,
) -> dict[str, str]:
    merged: dict[str, str] = {}
    if base:
        merged.update({str(k): str(v) for k, v in base.items()})
    if override:
        merged.update({str(k): str(v) for k, v in override.items()})
    return merged


def _merge_mounts(
    base: Mapping[str, Any] | None,
    override: Mapping[str, Any] | None,
) -> dict[str, Any]:
    merged: dict[str, Any] = copy.deepcopy(dict(base)) if base else {}
    if override:
        for key, value in override.items():
            if isinstance(value, Mapping) and isinstance(merged.get(key), Mapping):
                nested = copy.deepcopy(dict(merged[key]))
                nested.update(copy.deepcopy(dict(value)))
                merged[key] = nested
            else:
                merged[key] = copy.deepcopy(value)
    return merged


# ---------------------------------------------------------------------------
# 3. Variant Routing (`VariantRule`, `VariantRoutingConfig`)
# ---------------------------------------------------------------------------


class VariantRoutingError(ValueError):
    """Fail-closed variant routing error carrying the HTTP status code."""

    def __init__(self, message: str, *, status_code: int, code: str) -> None:
        super().__init__(message)
        self.status_code = status_code
        self.code = code


class AmbiguousHeaderError(VariantRoutingError):
    """Raised (400 Bad Request) when a routing header appears multiple times."""

    def __init__(self, header_name: str) -> None:
        super().__init__(
            f"duplicate occurrences of routing header {header_name!r}",
            status_code=400,
            code="ambiguous_header",
        )
        self.header_name = header_name


class InvalidRewrittenUriError(VariantRoutingError):
    """Raised (400 Bad Request) when prefix stripping yields a scheme-relative ``//`` path."""

    def __init__(self, path: str) -> None:
        super().__init__(
            f"stripping prefix produced invalid scheme-relative path for {path!r}",
            status_code=400,
            code="invalid_rewritten_uri",
        )
        self.path = path


@dataclass(frozen=True)
class VariantRule:
    """Declarative HTTP routing rule matching ``rvisor-infra-edge`` ``VariantRule``."""

    kind: VariantRuleKind
    header_name: str | None = None
    value: str | None = None
    prefix: str | None = None
    strip_prefix: bool = True
    variant: str | None = None

    @classmethod
    def header_exact(cls, header_name: str, value: str, variant: str) -> VariantRule:
        """Route to ``variant`` when ``header_name`` (case-insensitive) equals ``value``."""
        rule = cls(
            kind="header_exact",
            header_name=header_name,
            value=value,
            variant=variant,
        )
        rule.validate()
        return rule

    @classmethod
    def header_dispatch(cls, header_name: str) -> VariantRule:
        """Route using the trimmed value of ``header_name`` directly as the variant name."""
        rule = cls(kind="header_dispatch", header_name=header_name)
        rule.validate()
        return rule

    @classmethod
    def path_prefix(
        cls,
        prefix: str,
        variant: str,
        *,
        strip_prefix: bool = True,
    ) -> VariantRule:
        """Route on a segment-boundary path prefix, optionally stripping the prefix."""
        rule = cls(
            kind="path_prefix",
            prefix=prefix,
            strip_prefix=strip_prefix,
            variant=variant,
        )
        rule.validate()
        return rule

    def normalized_prefix(self) -> str:
        """Return the normalized path prefix (trailing slash stripped except ``"/"``)."""
        if self.kind != "path_prefix" or self.prefix is None:
            raise ValueError("normalized_prefix() is only valid for path_prefix rules")
        return _normalize_and_validate_prefix(self.prefix)

    def validate(self) -> None:
        """Validate this rule fail-closed against ``rvisor-infra-edge`` invariants."""
        if self.kind == "header_exact":
            _validate_header_name(self.header_name or "")
            validate_variant_name(self.variant or "")
            if not isinstance(self.value, str) or not self.value.strip():
                raise ValueError("variant header_exact value must be non-empty")
            if "\r" in self.value or "\n" in self.value:
                raise ValueError("variant header_exact value must not contain CR/LF")
        elif self.kind == "header_dispatch":
            _validate_header_name(self.header_name or "")
        elif self.kind == "path_prefix":
            _normalize_and_validate_prefix(self.prefix or "")
            validate_variant_name(self.variant or "")
            if not isinstance(self.strip_prefix, bool):
                raise ValueError(
                    f"variant path_prefix strip_prefix must be bool, got {self.strip_prefix!r}"
                )
        else:
            raise ValueError(f"unknown variant rule kind {self.kind!r}")

    def to_dict(self) -> dict[str, Any]:
        """Serialize to the ``GET /v1/ingress/lookup`` ``variant_rules`` JSON shape."""
        self.validate()
        if self.kind == "header_exact":
            return {
                "kind": "header_exact",
                "header_name": self.header_name,
                "value": self.value.strip() if self.value is not None else "",
                "variant": self.variant,
            }
        if self.kind == "header_dispatch":
            return {
                "kind": "header_dispatch",
                "header_name": self.header_name,
            }
        return {
            "kind": "path_prefix",
            "prefix": self.normalized_prefix(),
            "strip_prefix": self.strip_prefix,
            "variant": self.variant,
        }


@dataclass(frozen=True)
class VariantMatch:
    """Result of evaluating a request against :class:`VariantRoutingConfig`."""

    variant: str | None
    rewritten_path: str | None = None
    is_primary_fallback: bool = False


def _extract_single_header(
    headers: Mapping[str, str | Sequence[str]] | Sequence[tuple[str, str]],
    header_name: str,
) -> str | None:
    target = header_name.lower()
    values: list[str] = []

    if isinstance(headers, Mapping):
        for raw_key, raw_val in headers.items():
            if raw_key.lower() != target:
                continue
            if isinstance(raw_val, str):
                values.append(raw_val)
            else:
                values.extend(str(item) for item in raw_val)
    else:
        for raw_key, raw_val in headers:
            if raw_key.lower() == target:
                values.append(raw_val)

    if not values:
        return None
    if len(values) > 1:
        raise AmbiguousHeaderError(header_name)
    return values[0].strip()


def _match_path_prefix(
    raw_uri: str,
    prefix: str,
    strip_prefix: bool,
) -> tuple[bool, str | None]:
    parts = urlsplit(raw_uri)
    path = parts.path

    if prefix == "/":
        return (path.startswith("/"), None)

    if not path.startswith(prefix):
        return (False, None)
    rest = path[len(prefix) :]
    if rest and not rest.startswith("/"):
        return (False, None)
    if not strip_prefix:
        return (True, None)

    if not rest:
        new_path = "/"
    else:
        if rest.startswith("//"):
            raise InvalidRewrittenUriError(raw_uri)
        new_path = rest

    if parts.scheme or parts.netloc:
        rewritten = urlunsplit(
            (parts.scheme, parts.netloc, new_path, parts.query, parts.fragment)
        )
    else:
        rewritten = f"{new_path}?{parts.query}" if parts.query else new_path
    return (True, rewritten)


class VariantRoutingConfig:
    """Multi-variant pool routing configuration matching ``rvisor-infra-edge``."""

    def __init__(
        self,
        rules: Sequence[VariantRule] = (),
        variants: Mapping[str, Any] | Sequence[str] = (),
        *,
        default_variant: str | None = None,
        fallback_to_primary_pool: bool = False,
    ) -> None:
        self.rules: tuple[VariantRule, ...] = tuple(rules)
        if isinstance(variants, Mapping):
            self.variants: dict[str, Any] = dict(variants)
        else:
            self.variants = {name: {"variant": name} for name in variants}
        self.default_variant: str | None = default_variant
        self.fallback_to_primary_pool: bool = fallback_to_primary_pool

    def validate(self) -> None:
        """Validate all variant names, rules, and variant references fail-closed."""
        for variant_name in self.variants:
            validate_variant_name(variant_name)

        for rule in self.rules:
            rule.validate()
            if rule.variant is not None and rule.variant not in self.variants:
                raise ValueError(
                    f"variant rule references unknown variant {rule.variant!r}"
                )

        if self.default_variant is not None:
            validate_variant_name(self.default_variant)
            if self.default_variant not in self.variants:
                raise ValueError(
                    f"default_variant {self.default_variant!r} is not registered in variants"
                )

    def match_request(
        self,
        headers: Mapping[str, str | Sequence[str]] | Sequence[tuple[str, str]],
        path: str,
    ) -> VariantMatch | None:
        """Evaluate rules in order against ``headers`` and ``path``.

        - Returns :class:`VariantMatch` on match (or primary fallback).
        - Returns ``None`` when no variant matches or ``HeaderDispatch`` names an
          unknown variant (404 fail-closed, never falls back to ``default_variant``).
        - Raises :class:`AmbiguousHeaderError` (400) on duplicate routing headers.
        - Raises :class:`InvalidRewrittenUriError` (400) when prefix stripping yields
          a scheme-relative ``//`` path.
        """
        for rule in self.rules:
            if rule.kind == "header_exact":
                assert rule.header_name is not None
                assert rule.value is not None
                assert rule.variant is not None
                hdr_val = _extract_single_header(headers, rule.header_name)
                if hdr_val is None:
                    continue
                if hdr_val == rule.value.strip():
                    if rule.variant not in self.variants:
                        return None
                    return VariantMatch(variant=rule.variant)

            elif rule.kind == "header_dispatch":
                assert rule.header_name is not None
                hdr_val = _extract_single_header(headers, rule.header_name)
                if hdr_val is None:
                    continue
                if not hdr_val or hdr_val not in self.variants:
                    # Explicit HeaderDispatch with unknown/empty variant fails closed (404).
                    return None
                return VariantMatch(variant=hdr_val)

            elif rule.kind == "path_prefix":
                assert rule.variant is not None
                matched, rewritten = _match_path_prefix(
                    path, rule.normalized_prefix(), rule.strip_prefix
                )
                if matched:
                    if rule.variant not in self.variants:
                        return None
                    return VariantMatch(
                        variant=rule.variant,
                        rewritten_path=rewritten,
                    )

        if self.default_variant is not None:
            if self.default_variant not in self.variants:
                return None
            return VariantMatch(variant=self.default_variant)

        if self.fallback_to_primary_pool:
            return VariantMatch(variant=None, is_primary_fallback=True)

        return None

    def to_ingress_dict(self) -> dict[str, Any]:
        """Serialize to the ``ApiIngressDirectory`` multi-variant JSON contract."""
        self.validate()
        variant_entries: list[dict[str, Any]] = []
        for name, target in self.variants.items():
            if hasattr(target, "to_ingress_target_dict"):
                target_payload = target.to_ingress_target_dict()
            elif hasattr(target, "to_dict"):
                target_payload = target.to_dict()
            elif isinstance(target, Mapping):
                target_payload = dict(target)
            else:
                target_payload = {"service_id": str(target)}
            variant_entries.append({"variant": name, "target": target_payload})

        return {
            "variants": variant_entries,
            "variant_rules": [rule.to_dict() for rule in self.rules],
            "default_variant": self.default_variant,
        }


# ---------------------------------------------------------------------------
# 4. Decorators & `@cls` Class Blueprint (Zero Metaclass Hacks)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class MethodSpec:
    """Metadata for a single exported ``@method`` on a ``@cls`` class."""

    name: str
    attr_name: str
    batch: bool = False
    max_batch_size: int = 32
    wait_ms: int = 20

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "attr_name": self.attr_name,
            "batch": self.batch,
            "max_batch_size": self.max_batch_size,
            "wait_ms": self.wait_ms,
        }


def _mark_hook(hook_name: str, fn: _F | None = None) -> Any:
    def _decorate(func: _F) -> _F:
        if not callable(func):
            raise TypeError(f"@{hook_name} can only decorate callables")
        setattr(func, _RVISOR_HOOK_ATTR, hook_name)
        return func

    if fn is not None:
        return _decorate(fn)
    return _decorate


def on_init(fn: _F | None = None) -> Any:
    """Mark a class method as the cold-boot initialization hook ``on_init(origin)``."""
    return _mark_hook("on_init", fn)


def on_restore(fn: _F | None = None) -> Any:
    """Mark a class method as the snapshot restore/clone/fork hook ``on_restore(origin)``."""
    return _mark_hook("on_restore", fn)


def on_exit(fn: _F | None = None) -> Any:
    """Mark a class method as the graceful termination hook ``on_exit(reason)``."""
    return _mark_hook("on_exit", fn)


def method(
    fn: _F | None = None,
    *,
    name: str | None = None,
    batch: bool = False,
    max_batch_size: int = 32,
    wait_ms: int = 20,
) -> Any:
    """Mark a class method as an exported warm-pool RPC method.

    Preserves the underlying Python function unchanged so the class can still be
    instantiated and unit-tested directly without any runtime wrapper.
    """
    if isinstance(max_batch_size, bool) or not isinstance(max_batch_size, int) or max_batch_size < 1:
        raise ValueError(f"max_batch_size must be >= 1, got {max_batch_size!r}")
    if isinstance(wait_ms, bool) or not isinstance(wait_ms, int) or wait_ms < 0:
        raise ValueError(f"wait_ms must be >= 0, got {wait_ms!r}")
    if not isinstance(batch, bool):
        raise ValueError(f"batch must be bool, got {batch!r}")

    def _decorate(func: _F) -> _F:
        if not callable(func):
            raise TypeError("@method can only decorate callables")
        attr_name = getattr(func, "__name__", None)
        if not isinstance(attr_name, str) or not attr_name:
            raise ValueError("@method target must have a valid __name__")
        exported_name = attr_name if name is None else name
        if (
            not isinstance(exported_name, str)
            or not exported_name
            or exported_name.startswith("_")
            or any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in exported_name)
        ):
            raise ValueError(
                f"invalid exported @method name {exported_name!r}: must be non-empty, "
                "public (not starting with '_'), and contain no whitespace/control chars"
            )
        spec = MethodSpec(
            name=exported_name,
            attr_name=attr_name,
            batch=batch,
            max_batch_size=max_batch_size,
            wait_ms=wait_ms,
        )
        setattr(func, _RVISOR_METHOD_ATTR, spec)
        return func

    if fn is not None:
        return _decorate(fn)
    return _decorate


@dataclass(frozen=True)
class _CollectedClassMetadata:
    methods: dict[str, MethodSpec]
    hooks: dict[str, str]


def _collect_class_metadata(
    target_cls: type[Any],
    *,
    require_methods: bool = True,
) -> _CollectedClassMetadata:
    if not isinstance(target_cls, type):
        raise TypeError(f"expected a class, got {type(target_cls).__name__}")

    methods_by_attr: dict[str, MethodSpec] = {}
    hooks_by_kind: dict[str, str] = {}

    for base in reversed(target_cls.__mro__):
        if base is object:
            continue
        seen_hooks_in_class: dict[str, str] = {}
        seen_method_names_in_class: dict[str, str] = {}

        for attr_name, raw_value in base.__dict__.items():
            func = raw_value.__func__ if isinstance(raw_value, (classmethod, staticmethod)) else raw_value
            method_spec: MethodSpec | None = getattr(func, _RVISOR_METHOD_ATTR, None)
            if method_spec is not None:
                if attr_name.startswith("_"):
                    raise ValueError(
                        f"@method cannot be applied to private attribute {attr_name!r}"
                    )
                prev_attr = seen_method_names_in_class.get(method_spec.name)
                if prev_attr is not None and prev_attr != attr_name:
                    raise ValueError(
                        f"duplicate @method name {method_spec.name!r} on {target_cls.__name__} "
                        f"({prev_attr!r} and {attr_name!r})"
                    )
                seen_method_names_in_class[method_spec.name] = attr_name
                methods_by_attr[attr_name] = MethodSpec(
                    name=method_spec.name,
                    attr_name=attr_name,
                    batch=method_spec.batch,
                    max_batch_size=method_spec.max_batch_size,
                    wait_ms=method_spec.wait_ms,
                )

            hook_kind: str | None = getattr(func, _RVISOR_HOOK_ATTR, None)
            if hook_kind is not None:
                prev_hook_attr = seen_hooks_in_class.get(hook_kind)
                if prev_hook_attr is not None and prev_hook_attr != attr_name:
                    raise ValueError(
                        f"duplicate @{hook_kind} hook on {target_cls.__name__} "
                        f"({prev_hook_attr!r} and {attr_name!r})"
                    )
                seen_hooks_in_class[hook_kind] = attr_name
                hooks_by_kind[hook_kind] = attr_name

    methods: dict[str, MethodSpec] = {}
    for attr_name, spec in methods_by_attr.items():
        if spec.name in methods and methods[spec.name].attr_name != attr_name:
            raise ValueError(
                f"duplicate @method name {spec.name!r} on {target_cls.__name__} "
                f"({methods[spec.name].attr_name!r} and {attr_name!r})"
            )
        methods[spec.name] = spec

    if require_methods and not methods:
        raise ValueError(
            f"@cls class {target_cls.__name__!r} must declare at least one @method"
        )

    return _CollectedClassMetadata(methods=methods, hooks=hooks_by_kind)


def _invoke_lifecycle_hook(instance: Any, attr_name: str, arg: Any) -> Any:
    """Invoke a lifecycle hook supporting both 0-arg ``(self)`` and 1-arg ``(self, arg)``."""
    bound = getattr(instance, attr_name)
    sig = inspect.signature(bound)
    accepts_positional = any(
        param.kind
        in (
            inspect.Parameter.POSITIONAL_ONLY,
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
            inspect.Parameter.VAR_POSITIONAL,
        )
        for param in sig.parameters.values()
    )
    if accepts_positional:
        return bound(arg)
    return bound()


@dataclass(frozen=True)
class ClsSpec:
    """Serializable blueprint specification for a ``@cls`` warm pool."""

    name: str
    class_name: str
    methods: dict[str, MethodSpec]
    init_snapshot: bool
    has_on_init: bool
    has_on_restore: bool
    has_on_exit: bool
    image: str | None = None
    gpu: str | None = None
    vcpus: int | None = None
    ram_mib: int | None = None
    env: dict[str, str] = field(default_factory=dict)
    mounts: dict[str, Any] = field(default_factory=dict)
    min_replicas: int = 0
    max_replicas: int = 10
    port: int | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "class_name": self.class_name,
            "methods": {k: v.to_dict() for k, v in self.methods.items()},
            "init_snapshot": self.init_snapshot,
            "hooks": {
                "on_init": self.has_on_init,
                "on_restore": self.has_on_restore,
                "on_exit": self.has_on_exit,
            },
            "image": self.image,
            "gpu": self.gpu,
            "vcpus": self.vcpus,
            "ram_mib": self.ram_mib,
            "env": dict(self.env),
            "mounts": copy.deepcopy(self.mounts),
            "min_replicas": self.min_replicas,
            "max_replicas": self.max_replicas,
            "port": self.port,
        }


@dataclass(frozen=True)
class ClsVariantPool:
    """Explicit variant pool created via ``MyModel.pool(variant, ...)``."""

    service_name: str
    variant: str
    service_id: str
    cls_spec: ClsSpec
    image: str | None
    gpu: str | None
    vcpus: int | None
    ram_mib: int | None
    env: dict[str, str]
    mounts: dict[str, Any]
    min_replicas: int
    max_replicas: int
    init_snapshot: bool
    base_snapshot_enabled: bool
    variant_init_snapshot_enabled: bool
    routing_rule: VariantRule | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "service_name": self.service_name,
            "variant": self.variant,
            "service_id": self.service_id,
            "class_name": self.cls_spec.class_name,
            "methods": {k: v.to_dict() for k, v in self.cls_spec.methods.items()},
            "image": self.image,
            "gpu": self.gpu,
            "vcpus": self.vcpus,
            "ram_mib": self.ram_mib,
            "env": dict(self.env),
            "mounts": copy.deepcopy(self.mounts),
            "min_replicas": self.min_replicas,
            "max_replicas": self.max_replicas,
            "init_snapshot": self.init_snapshot,
            "snapshots": {
                "base_snapshot_enabled": self.base_snapshot_enabled,
                "variant_init_snapshot_enabled": self.variant_init_snapshot_enabled,
            },
            "routing_rule": self.routing_rule.to_dict() if self.routing_rule else None,
        }


class ClsBlueprint:
    """Direct-instantiable blueprint wrapper returned by ``@cls``."""

    def __init__(
        self,
        target_cls: type[Any],
        *,
        name: str | None = None,
        image: str | None = None,
        gpu: str | None = None,
        vcpus: int | None = None,
        ram_mib: int | None = None,
        env: Mapping[str, str] | None = None,
        mounts: Mapping[str, Any] | None = None,
        init_snapshot: bool = True,
        min_replicas: int = 0,
        max_replicas: int = 10,
        port: int | None = None,
    ) -> None:
        _validate_replica_bounds(min_replicas, max_replicas)
        _validate_port(port)

        meta = _collect_class_metadata(target_cls, require_methods=True)
        resolved_name = target_cls.__name__ if name is None else name
        if not isinstance(resolved_name, str) or not resolved_name.strip():
            raise ValueError(f"invalid @cls name {resolved_name!r}")

        self.target_cls: type[Any] = target_cls
        self.__wrapped__ = target_cls
        self.__name__ = target_cls.__name__
        self.__qualname__ = target_cls.__qualname__
        self.__doc__ = target_cls.__doc__
        self.__module__ = target_cls.__module__

        self._meta = meta
        self._spec = ClsSpec(
            name=resolved_name,
            class_name=target_cls.__name__,
            methods=dict(meta.methods),
            init_snapshot=bool(init_snapshot),
            has_on_init="on_init" in meta.hooks,
            has_on_restore="on_restore" in meta.hooks,
            has_on_exit="on_exit" in meta.hooks,
            image=image,
            gpu=gpu,
            vcpus=vcpus,
            ram_mib=ram_mib,
            env=_merge_env(env, None),
            mounts=_merge_mounts(mounts, None),
            min_replicas=min_replicas,
            max_replicas=max_replicas,
            port=port,
        )
        self._pools: dict[str, ClsVariantPool] = {}

    def __call__(self, *args: Any, **kwargs: Any) -> Any:
        """Instantiate the underlying Python class directly for local unit tests."""
        return self.target_cls(*args, **kwargs)

    def __getattr__(self, item: str) -> Any:
        return getattr(self.target_cls, item)

    def spec(self) -> ClsSpec:
        """Return the immutable :class:`ClsSpec` for this blueprint."""
        return self._spec

    def pool(
        self,
        variant: str,
        *,
        env: Mapping[str, str] | None = None,
        mounts: Mapping[str, Any] | None = None,
        gpu: str | None = None,
        vcpus: int | None = None,
        ram_mib: int | None = None,
        min_replicas: int | None = None,
        max_replicas: int | None = None,
        init_snapshot: bool | None = None,
        routing_rule: VariantRule | None = None,
    ) -> ClsVariantPool:
        """Register an explicit named variant pool inheriting base blueprint config."""
        validate_variant_name(variant)
        if variant in self._pools:
            raise ValueError(
                f"duplicate variant {variant!r} on @cls blueprint {self._spec.name!r}"
            )

        resolved_min = self._spec.min_replicas if min_replicas is None else min_replicas
        resolved_max = self._spec.max_replicas if max_replicas is None else max_replicas
        _validate_replica_bounds(resolved_min, resolved_max)

        resolved_init_snapshot = (
            self._spec.init_snapshot if init_snapshot is None else bool(init_snapshot)
        )
        if routing_rule is not None:
            routing_rule.validate()
            if routing_rule.variant is not None and routing_rule.variant != variant:
                raise ValueError(
                    f"routing_rule targets variant {routing_rule.variant!r}, "
                    f"expected {variant!r}"
                )

        pool = ClsVariantPool(
            service_name=self._spec.name,
            variant=variant,
            service_id=f"{self._spec.name}--{variant}",
            cls_spec=self._spec,
            image=self._spec.image,
            gpu=self._spec.gpu if gpu is None else gpu,
            vcpus=self._spec.vcpus if vcpus is None else vcpus,
            ram_mib=self._spec.ram_mib if ram_mib is None else ram_mib,
            env=_merge_env(self._spec.env, env),
            mounts=_merge_mounts(self._spec.mounts, mounts),
            min_replicas=resolved_min,
            max_replicas=resolved_max,
            init_snapshot=resolved_init_snapshot,
            base_snapshot_enabled=self._spec.init_snapshot,
            variant_init_snapshot_enabled=resolved_init_snapshot,
            routing_rule=routing_rule,
        )
        self._pools[variant] = pool
        return pool

    def pools(self) -> dict[str, ClsVariantPool]:
        """Return a copy of all registered variant pools."""
        return dict(self._pools)

    def runtime(
        self,
        *,
        init_args: Sequence[Any] = (),
        init_kwargs: Mapping[str, Any] | None = None,
        guest_dir: str | Path = DEFAULT_GUEST_DIR,
        events_path: str | Path | None = None,
        ready_path: str | Path | None = None,
        job_id: str = "",
        variant: str | None = None,
        auto_poll_lifecycle: bool = True,
        install_signal_handlers: bool = True,
        exit_signals: tuple[int, ...] = (signal.SIGTERM, signal.SIGINT),
    ) -> ClsRuntime:
        """Create a :class:`ClsRuntime` bound to this blueprint."""
        return ClsRuntime(
            self,
            init_args=init_args,
            init_kwargs=init_kwargs,
            guest_dir=guest_dir,
            events_path=events_path,
            ready_path=ready_path,
            job_id=job_id,
            variant=variant,
            auto_poll_lifecycle=auto_poll_lifecycle,
            install_signal_handlers=install_signal_handlers,
            exit_signals=exit_signals,
        )


def cls(
    target_cls: type[Any] | None = None,
    *,
    name: str | None = None,
    image: str | None = None,
    gpu: str | None = None,
    vcpus: int | None = None,
    ram_mib: int | None = None,
    env: Mapping[str, str] | None = None,
    mounts: Mapping[str, Any] | None = None,
    init_snapshot: bool = True,
    min_replicas: int = 0,
    max_replicas: int = 10,
    port: int | None = None,
) -> Any:
    """Decorate a plain Python class as a multi-method warm-pool :class:`ClsBlueprint`."""

    def _decorate(klass: type[Any]) -> ClsBlueprint:
        return ClsBlueprint(
            klass,
            name=name,
            image=image,
            gpu=gpu,
            vcpus=vcpus,
            ram_mib=ram_mib,
            env=env,
            mounts=mounts,
            init_snapshot=init_snapshot,
            min_replicas=min_replicas,
            max_replicas=max_replicas,
            port=port,
        )

    if target_cls is not None:
        return _decorate(target_cls)
    return _decorate


# ---------------------------------------------------------------------------
# 5. In-Guest Multi-Method Warm Pool Runtime (`ClsRuntime`)
# ---------------------------------------------------------------------------


class ClsRuntime:
    """In-guest runtime driving a ``@cls`` blueprint or decorated class."""

    def __init__(
        self,
        target: ClsBlueprint | type[Any],
        *,
        init_args: Sequence[Any] = (),
        init_kwargs: Mapping[str, Any] | None = None,
        guest_dir: str | Path = DEFAULT_GUEST_DIR,
        events_path: str | Path | None = None,
        ready_path: str | Path | None = None,
        init_snapshot: bool | None = None,
        job_id: str = "",
        variant: str | None = None,
        auto_poll_lifecycle: bool = True,
        install_signal_handlers: bool = True,
        exit_signals: tuple[int, ...] = (signal.SIGTERM, signal.SIGINT),
    ) -> None:
        if isinstance(target, ClsBlueprint):
            self._target_cls: type[Any] = target.target_cls
            self._meta = target._meta
            self._init_snapshot = (
                target.spec().init_snapshot
                if init_snapshot is None
                else bool(init_snapshot)
            )
        else:
            self._target_cls = target
            self._meta = _collect_class_metadata(target, require_methods=True)
            self._init_snapshot = True if init_snapshot is None else bool(init_snapshot)

        if variant is not None:
            validate_variant_name(variant)

        self._init_args = tuple(init_args)
        self._init_kwargs = dict(init_kwargs) if init_kwargs else {}
        self._guest_dir = Path(guest_dir)
        self._events_path = (
            Path(events_path) if events_path is not None else self._guest_dir / "events"
        )
        self._ready_path = (
            Path(ready_path) if ready_path is not None else self._guest_dir / "ready"
        )
        self._job_id = job_id
        self._variant = variant
        self._auto_poll_lifecycle = auto_poll_lifecycle
        self._install_signal_handlers = install_signal_handlers
        self._exit_signals = tuple(exit_signals)

        self._instance: Any = None
        self._started = False
        self._exited = False
        self._exit_reason: str | None = None
        self._ready_signaled = False
        self._origin: LifecycleOrigin = "cold_boot"
        self._last_events = GuestEvents()
        self._exit_handle: OnExitHandle | None = None

    @property
    def instance(self) -> Any:
        return self._instance

    @property
    def started(self) -> bool:
        return self._started

    @property
    def exited(self) -> bool:
        return self._exited

    @property
    def exit_reason(self) -> str | None:
        return self._exit_reason

    @property
    def ready_signaled(self) -> bool:
        return self._ready_signaled

    @property
    def last_events(self) -> GuestEvents:
        return self._last_events

    @property
    def methods(self) -> dict[str, MethodSpec]:
        return dict(self._meta.methods)

    @property
    def lifecycle_context(self) -> LifecycleContext:
        return LifecycleContext(
            origin=self._origin,
            job_id=self._job_id,
            variant=self._variant,
            events=self._last_events,
        )

    def start(self) -> Any:
        """Instantiate the target class, run ``@on_init``, arm hooks, and signal ready."""
        if self._started:
            raise RuntimeError("ClsRuntime is already started")

        instance = self._target_cls(*self._init_args, **self._init_kwargs)
        self._instance = instance
        self._exited = False
        self._exit_reason = None
        self._origin = "cold_boot"

        on_init_attr = self._meta.hooks.get("on_init")
        if on_init_attr is not None:
            try:
                _invoke_lifecycle_hook(instance, on_init_attr, "cold_boot")
            except BaseException:
                self._instance = None
                raise

        # Capture the pre-snapshot baseline events and arm exit handlers BEFORE
        # writing /run/rvisor/ready (which is the init-snapshot freeze barrier),
        # so clones/restores resuming right after ready detect their first event.
        self._last_events = read_guest_events(self._events_path)
        self._started = True

        if self._install_signal_handlers:
            self._exit_handle = register_guest_on_exit(
                self._handle_signal_exit,
                guest_dir=self._guest_dir,
                signals=self._exit_signals,
                chain_previous=True,
            )

        if self._init_snapshot:
            self._ready_signaled = signal_guest_ready(self._ready_path)

        return instance

    def _handle_signal_exit(self, reason: str) -> None:
        self._fire_exit(reason=reason, unregister=False)

    def poll_lifecycle(self) -> LifecycleOrigin | None:
        """Poll ``/run/rvisor/events`` and invoke ``@on_restore(origin)`` if advanced."""
        if not self._started:
            raise RuntimeError("ClsRuntime must be started before poll_lifecycle()")

        current = read_guest_events(self._events_path)
        origin = detect_restore_origin(self._last_events, current)
        self._last_events = current

        if origin is not None:
            self._origin = origin
            on_restore_attr = self._meta.hooks.get("on_restore")
            if on_restore_attr is not None:
                _invoke_lifecycle_hook(self._instance, on_restore_attr, origin)
        return origin

    def dispatch(
        self,
        method_name: str,
        args: Sequence[Any] = (),
        kwargs: Mapping[str, Any] | None = None,
    ) -> Any:
        """Dispatch a call strictly to an exported ``@method`` on the shared instance."""
        if not self._started:
            raise RuntimeError("ClsRuntime must be started before dispatch()")
        if not isinstance(method_name, str) or method_name.startswith("_"):
            raise KeyError(f"unknown or private method {method_name!r}")
        spec = self._meta.methods.get(method_name)
        if spec is None:
            raise KeyError(f"method {method_name!r} is not exported via @method")

        if self._auto_poll_lifecycle:
            self.poll_lifecycle()

        bound = getattr(self._instance, spec.attr_name)
        return bound(*args, **(kwargs or {}))

    def dispatch_envelope(self, payload: Mapping[str, Any]) -> dict[str, Any]:
        """Dispatch a JSON-style ``{"method", "args", "kwargs"}`` request envelope."""
        if not isinstance(payload, Mapping):
            return {
                "ok": False,
                "error": "envelope payload must be a mapping",
                "error_type": "TypeError",
            }
        method_name = payload.get("method")
        if not isinstance(method_name, str) or not method_name:
            return {
                "ok": False,
                "error": "envelope missing non-empty string 'method'",
                "error_type": "ValueError",
            }
        raw_args = payload.get("args", ())
        if isinstance(raw_args, (str, bytes)) or not isinstance(raw_args, Sequence):
            return {
                "ok": False,
                "error": "envelope 'args' must be a sequence",
                "error_type": "TypeError",
            }
        raw_kwargs = payload.get("kwargs", {})
        if not isinstance(raw_kwargs, Mapping):
            return {
                "ok": False,
                "error": "envelope 'kwargs' must be a mapping",
                "error_type": "TypeError",
            }

        try:
            result = self.dispatch(method_name, args=raw_args, kwargs=raw_kwargs)
        except Exception as exc:
            return {
                "ok": False,
                "error": str(exc),
                "error_type": type(exc).__name__,
            }
        return {"ok": True, "result": result}

    def _fire_exit(self, *, reason: str, unregister: bool) -> bool:
        if unregister and self._exit_handle is not None:
            self._exit_handle.unregister()
            self._exit_handle = None

        if not self._started or self._exited:
            return False

        self._exited = True
        self._exit_reason = reason

        on_exit_attr = self._meta.hooks.get("on_exit")
        if on_exit_attr is not None:
            _invoke_lifecycle_hook(self._instance, on_exit_attr, reason)
        return True

    def shutdown(self, reason: str = "user_shutdown") -> bool:
        """Idempotently invoke ``@on_exit(reason)`` at most once and unregister signals."""
        return self._fire_exit(reason=reason, unregister=True)

    def __enter__(self) -> ClsRuntime:
        if not self._started:
            self.start()
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: Any,
    ) -> None:
        self.shutdown(reason="user_shutdown")


# ---------------------------------------------------------------------------
# 6. `ServerTemplate` & Multi-Variant Pools
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ServerVariantPool:
    """Named variant pool instantiated from a :class:`ServerTemplate`."""

    template_name: str
    variant: str
    service_id: str
    image: str
    command: tuple[str, ...]
    port: int
    env: dict[str, str]
    mounts: dict[str, Any]
    gpu: str | None
    vcpus: int | None
    ram_mib: int | None
    min_replicas: int
    max_replicas: int
    health_path: str
    base_snapshot_enabled: bool
    variant_init_snapshot_enabled: bool
    routing_rule: VariantRule | None = None

    @property
    def snapshot_strategy(self) -> str:
        if self.base_snapshot_enabled and self.variant_init_snapshot_enabled:
            return "two_stage_hierarchical"
        if self.variant_init_snapshot_enabled:
            return "variant_init_only"
        if self.base_snapshot_enabled:
            return "base_only"
        return "disabled"

    def to_ingress_target_dict(self) -> dict[str, Any]:
        return {
            "service_id": self.service_id,
            "port": self.port,
            "min_replicas": self.min_replicas,
            "max_replicas": self.max_replicas,
            "health_path": self.health_path,
        }

    def to_dict(self) -> dict[str, Any]:
        return {
            "template_name": self.template_name,
            "variant": self.variant,
            "service_id": self.service_id,
            "image": self.image,
            "command": list(self.command),
            "port": self.port,
            "env": dict(self.env),
            "mounts": copy.deepcopy(self.mounts),
            "gpu": self.gpu,
            "vcpus": self.vcpus,
            "ram_mib": self.ram_mib,
            "min_replicas": self.min_replicas,
            "max_replicas": self.max_replicas,
            "health_path": self.health_path,
            "snapshots": {
                "base_snapshot_enabled": self.base_snapshot_enabled,
                "variant_init_snapshot_enabled": self.variant_init_snapshot_enabled,
                "strategy": self.snapshot_strategy,
            },
            "routing_rule": self.routing_rule.to_dict() if self.routing_rule else None,
        }


class ServerTemplate:
    """Multi-variant HTTP server template with two-stage hierarchical snapshots."""

    def __init__(
        self,
        name: str,
        *,
        image: str,
        command: str | Sequence[str],
        port: int = 8000,
        env: Mapping[str, str] | None = None,
        mounts: Mapping[str, Any] | None = None,
        vcpus: int | None = None,
        ram_mib: int | None = None,
        gpu: str | None = None,
        base_snapshot: bool = True,
        init_snapshot: bool = True,
        health_path: str = "/health",
        default_variant: str | None = None,
    ) -> None:
        validate_variant_name(name)
        if not isinstance(image, str) or not image.strip():
            raise ValueError("ServerTemplate image must be a non-empty string")
        if isinstance(command, str):
            if not command.strip():
                raise ValueError("ServerTemplate command must be non-empty")
            resolved_cmd: tuple[str, ...] = (command,)
        else:
            resolved_cmd = tuple(str(part) for part in command)
            if not resolved_cmd:
                raise ValueError("ServerTemplate command must be non-empty")

        validated_port = _validate_port(port)
        assert validated_port is not None
        if not isinstance(health_path, str) or not health_path.startswith("/"):
            raise ValueError(f"health_path must start with '/', got {health_path!r}")
        if default_variant is not None:
            validate_variant_name(default_variant)

        self.name = name
        self.image = image
        self.command = resolved_cmd
        self.port = validated_port
        self.env = _merge_env(env, None)
        self.mounts = _merge_mounts(mounts, None)
        self.vcpus = vcpus
        self.ram_mib = ram_mib
        self.gpu = gpu
        self.base_snapshot = bool(base_snapshot)
        self.init_snapshot = bool(init_snapshot)
        self.health_path = health_path
        self.default_variant = default_variant

        self._pools: dict[str, ServerVariantPool] = {}
        self._rules: list[VariantRule] = []

    def pool(
        self,
        variant: str,
        *,
        env: Mapping[str, str] | None = None,
        mounts: Mapping[str, Any] | None = None,
        gpu: str | None = None,
        vcpus: int | None = None,
        ram_mib: int | None = None,
        min_replicas: int = 0,
        max_replicas: int = 10,
        init_snapshot: bool | None = None,
        routing_rule: VariantRule | None = None,
    ) -> ServerVariantPool:
        """Create and register a named variant pool inheriting base shell config."""
        validate_variant_name(variant)
        if variant in self._pools:
            raise ValueError(
                f"duplicate variant {variant!r} on ServerTemplate {self.name!r}"
            )
        _validate_replica_bounds(min_replicas, max_replicas)

        if routing_rule is not None:
            routing_rule.validate()
            if routing_rule.variant is not None and routing_rule.variant != variant:
                raise ValueError(
                    f"routing_rule targets variant {routing_rule.variant!r}, "
                    f"expected {variant!r}"
                )

        resolved_init_snapshot = (
            self.init_snapshot if init_snapshot is None else bool(init_snapshot)
        )
        variant_pool = ServerVariantPool(
            template_name=self.name,
            variant=variant,
            service_id=f"{self.name}--{variant}",
            image=self.image,
            command=self.command,
            port=self.port,
            env=_merge_env(self.env, env),
            mounts=_merge_mounts(self.mounts, mounts),
            gpu=self.gpu if gpu is None else gpu,
            vcpus=self.vcpus if vcpus is None else vcpus,
            ram_mib=self.ram_mib if ram_mib is None else ram_mib,
            min_replicas=min_replicas,
            max_replicas=max_replicas,
            health_path=self.health_path,
            base_snapshot_enabled=self.base_snapshot,
            variant_init_snapshot_enabled=resolved_init_snapshot,
            routing_rule=routing_rule,
        )
        self._pools[variant] = variant_pool
        return variant_pool

    def add_rule(self, rule: VariantRule) -> ServerTemplate:
        """Append a template-level :class:`VariantRule` (e.g. ``header_dispatch``)."""
        rule.validate()
        self._rules.append(rule)
        return self

    def pools(self) -> dict[str, ServerVariantPool]:
        """Return a copy of all registered variant pools."""
        return dict(self._pools)

    def routing_config(
        self,
        *,
        extra_rules: Sequence[VariantRule] = (),
        fallback_to_primary_pool: bool = False,
    ) -> VariantRoutingConfig:
        """Build and validate the :class:`VariantRoutingConfig` for this template."""
        rules: list[VariantRule] = []
        for pool in self._pools.values():
            if pool.routing_rule is not None:
                rules.append(pool.routing_rule)
        rules.extend(self._rules)
        rules.extend(extra_rules)

        config = VariantRoutingConfig(
            rules=rules,
            variants=self._pools,
            default_variant=self.default_variant,
            fallback_to_primary_pool=fallback_to_primary_pool,
        )
        config.validate()
        return config

    def to_deploy_spec(self) -> dict[str, Any]:
        """Emit the full multi-variant deployment specification including ingress routing."""
        routing = self.routing_config()
        return {
            "name": self.name,
            "image": self.image,
            "command": list(self.command),
            "port": self.port,
            "env": dict(self.env),
            "mounts": copy.deepcopy(self.mounts),
            "vcpus": self.vcpus,
            "ram_mib": self.ram_mib,
            "gpu": self.gpu,
            "health_path": self.health_path,
            "snapshots": {
                "base_snapshot_enabled": self.base_snapshot,
                "default_variant_init_snapshot_enabled": self.init_snapshot,
            },
            "default_variant": self.default_variant,
            "pools": {name: pool.to_dict() for name, pool in self._pools.items()},
            "ingress": routing.to_ingress_dict(),
        }


__all__ = [
    "AmbiguousHeaderError",
    "ClsBlueprint",
    "ClsRuntime",
    "ClsSpec",
    "ClsVariantPool",
    "DEFAULT_EVENTS_PATH",
    "DEFAULT_MAINTENANCE_PATH",
    "DEFAULT_READY_PATH",
    "GuestEvents",
    "InvalidRewrittenUriError",
    "LifecycleContext",
    "LifecycleOrigin",
    "MethodSpec",
    "ServerTemplate",
    "ServerVariantPool",
    "VariantMatch",
    "VariantRoutingConfig",
    "VariantRoutingError",
    "VariantRule",
    "VariantRuleKind",
    "cls",
    "detect_restore_origin",
    "method",
    "on_exit",
    "on_init",
    "on_restore",
    "parse_guest_events",
    "read_guest_events",
    "signal_guest_ready",
    "validate_variant_name",
]
