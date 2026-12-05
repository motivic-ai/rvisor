"""Tenant secrets management and sandbox secret mounts (`#2896`)."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import re
from typing import Any, Mapping, Sequence, TYPE_CHECKING

if TYPE_CHECKING:
    from .client import Client
    from .types import DeletedResponse

MAX_SECRET_NAME_LEN: int = 128
_SECRET_NAME_RE = re.compile(r"^[A-Za-z0-9_.-]+\Z")


def validate_secret_name(name: str) -> str:
    """Validate a tenant secret name (`[A-Za-z0-9_.-]+`, `1..=128`, no path traversal)."""
    if not isinstance(name, str) or not name:
        raise ValueError("secret name must be a non-empty string")
    if len(name) > MAX_SECRET_NAME_LEN:
        raise ValueError(
            f"secret name {name!r} exceeds maximum length of {MAX_SECRET_NAME_LEN}"
        )
    if name in (".", "..") or ".." in name or "/" in name:
        raise ValueError(f"secret name {name!r} contains invalid path traversal sequence")
    if not _SECRET_NAME_RE.match(name):
        raise ValueError(f"secret name {name!r} must match [A-Za-z0-9_.-]+")
    return name


def validate_secret_host(host: str) -> str:
    """Validate an allowed egress host pattern (non-empty, no whitespace/control chars)."""
    if not isinstance(host, str) or not host:
        raise ValueError("secret allowed_hosts entry must be a non-empty string")
    if any(ord(ch) <= 0x20 or ord(ch) == 0x7F for ch in host):
        raise ValueError(
            f"secret allowed_hosts entry {host!r} must not contain whitespace or control characters"
        )
    return host


class SecretMountMode(str, Enum):
    """How a secret is injected into a sandbox (`egress` or `env`)."""

    EGRESS = "egress"
    ENV = "env"

    @classmethod
    def coerce(cls, value: str | SecretMountMode) -> SecretMountMode:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid SecretMountMode {value!r} (expected 'egress' or 'env')")
        normalized = value.strip()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(f"invalid SecretMountMode {value!r} (expected 'egress' or 'env')")


class SecretSubstitutionScope(str, Enum):
    """Scope where an egress proxy substitutes a secret placeholder."""

    HEADERS = "headers"
    BODY = "body"
    HEADERS_AND_BODY = "headers_and_body"

    @classmethod
    def coerce(cls, value: str | SecretSubstitutionScope) -> SecretSubstitutionScope:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(
                f"invalid SecretSubstitutionScope {value!r} "
                "(expected 'headers', 'body', or 'headers_and_body')"
            )
        normalized = value.strip()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid SecretSubstitutionScope {value!r} "
            "(expected 'headers', 'body', or 'headers_and_body')"
        )


@dataclass(frozen=True)
class SecretMount:
    """Secret mount specification attached to `CreateSandboxRequest`."""

    name: str
    mode: SecretMountMode
    allowed_hosts: tuple[str, ...] | None = None
    placeholder: str | None = None
    scope: SecretSubstitutionScope | None = None
    env_var: str | None = None

    def __post_init__(self) -> None:
        object.__setattr__(self, "mode", SecretMountMode.coerce(self.mode))
        if self.allowed_hosts is not None:
            if isinstance(self.allowed_hosts, (str, bytes)):
                raise ValueError("allowed_hosts must be a sequence of host strings")
            object.__setattr__(self, "allowed_hosts", tuple(self.allowed_hosts))
        if self.scope is not None:
            object.__setattr__(self, "scope", SecretSubstitutionScope.coerce(self.scope))
        self.validate()

    def validate(self) -> None:
        validate_secret_name(self.name)
        if self.mode == SecretMountMode.EGRESS:
            if not self.allowed_hosts:
                raise ValueError(
                    f"egress secret mount {self.name!r} requires non-empty allowed_hosts"
                )
            for host in self.allowed_hosts:
                validate_secret_host(host)
        elif self.allowed_hosts is not None:
            for host in self.allowed_hosts:
                validate_secret_host(host)
        if self.placeholder is not None:
            if not isinstance(self.placeholder, str) or not self.placeholder or any(
                ch in self.placeholder for ch in ("\x00", "\r", "\n")
            ):
                raise ValueError("placeholder must be non-empty without NUL or newlines")
        if self.env_var is not None:
            if (
                not isinstance(self.env_var, str)
                or not self.env_var
                or any(ord(ch) <= 0x20 or ord(ch) == 0x7F or ch == "=" for ch in self.env_var)
            ):
                raise ValueError(f"invalid secret env_var {self.env_var!r}")

    def to_dict(self) -> dict[str, Any]:
        self.validate()
        out: dict[str, Any] = {
            "name": self.name,
            "mode": self.mode.value,
        }
        if self.allowed_hosts is not None:
            out["allowed_hosts"] = list(self.allowed_hosts)
        if self.placeholder is not None:
            out["placeholder"] = self.placeholder
        if self.scope is not None:
            out["scope"] = self.scope.value
        if self.env_var is not None:
            out["env_var"] = self.env_var
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> SecretMount:
        name = data.get("name")
        mode = data.get("mode")
        if not isinstance(name, str):
            raise ValueError("missing or invalid 'name' in SecretMount")
        if not isinstance(mode, str):
            raise ValueError("missing or invalid 'mode' in SecretMount")
        raw_hosts = data.get("allowed_hosts")
        hosts = tuple(raw_hosts) if raw_hosts is not None else None
        raw_scope = data.get("scope")
        return cls(
            name=name,
            mode=SecretMountMode.coerce(mode),
            allowed_hosts=hosts,
            placeholder=data.get("placeholder"),
            scope=SecretSubstitutionScope.coerce(raw_scope) if raw_scope is not None else None,
            env_var=data.get("env_var"),
        )


@dataclass(frozen=True)
class PutSecretRequest:
    """Request payload for `PUT /v1/secrets/{name}` with redacted `__repr__`."""

    value: str
    description: str | None = None
    allowed_hosts: tuple[str, ...] | None = None

    def __post_init__(self) -> None:
        if self.allowed_hosts is not None:
            if isinstance(self.allowed_hosts, (str, bytes)):
                raise ValueError("allowed_hosts must be a sequence of host strings")
            object.__setattr__(self, "allowed_hosts", tuple(self.allowed_hosts))
        self.validate()

    def __repr__(self) -> str:
        return (
            f"PutSecretRequest(value='[REDACTED]', description={self.description!r}, "
            f"allowed_hosts={self.allowed_hosts!r})"
        )

    def validate(self) -> None:
        if not isinstance(self.value, str) or not self.value:
            raise ValueError("secret value must be a non-empty string")
        if self.allowed_hosts is not None:
            for host in self.allowed_hosts:
                validate_secret_host(host)

    def to_dict(self) -> dict[str, Any]:
        self.validate()
        out: dict[str, Any] = {"value": self.value}
        if self.description is not None:
            out["description"] = self.description
        if self.allowed_hosts is not None:
            out["allowed_hosts"] = list(self.allowed_hosts)
        return out


@dataclass(frozen=True)
class SecretMetadata:
    """Metadata returned by `PUT/GET /v1/secrets/{name}` and `GET /v1/secrets`."""

    name: str
    version: int
    created_unix_ms: int
    updated_unix_ms: int
    description: str | None = None
    allowed_hosts: tuple[str, ...] | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> SecretMetadata:
        name = data.get("name")
        version = data.get("version")
        created = data.get("created_unix_ms")
        updated = data.get("updated_unix_ms")
        if not isinstance(name, str) or not name:
            raise ValueError("missing or invalid 'name' in SecretMetadata")
        if isinstance(version, bool) or not isinstance(version, int) or version < 0:
            raise ValueError("missing or invalid 'version' in SecretMetadata")
        if isinstance(created, bool) or not isinstance(created, int) or created < 0:
            raise ValueError("missing or invalid 'created_unix_ms' in SecretMetadata")
        if isinstance(updated, bool) or not isinstance(updated, int) or updated < 0:
            raise ValueError("missing or invalid 'updated_unix_ms' in SecretMetadata")
        raw_hosts = data.get("allowed_hosts")
        hosts = tuple(str(h) for h in raw_hosts) if raw_hosts is not None else None
        desc = data.get("description")
        return cls(
            name=name,
            version=version,
            description=str(desc) if desc is not None else None,
            allowed_hosts=hosts,
            created_unix_ms=created,
            updated_unix_ms=updated,
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "name": self.name,
            "version": self.version,
            "created_unix_ms": self.created_unix_ms,
            "updated_unix_ms": self.updated_unix_ms,
        }
        if self.description is not None:
            out["description"] = self.description
        if self.allowed_hosts is not None:
            out["allowed_hosts"] = list(self.allowed_hosts)
        return out


@dataclass(frozen=True)
class SecretListResponse:
    """Paginated response from `GET /v1/secrets`."""

    items: tuple[SecretMetadata, ...]
    next_cursor: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> SecretListResponse:
        raw_items = data.get("items")
        if not isinstance(raw_items, list):
            raise ValueError("missing 'items' list in SecretListResponse")
        items = tuple(SecretMetadata.from_dict(item) for item in raw_items)
        raw_cursor = data.get("next_cursor")
        return cls(
            items=items,
            next_cursor=str(raw_cursor) if raw_cursor is not None else None,
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {"items": [item.to_dict() for item in self.items]}
        if self.next_cursor is not None:
            out["next_cursor"] = self.next_cursor
        return out


class Secret:
    """Ergonomic helper for building secret mounts and managing tenant secrets."""

    def __init__(self, name: str, *, value: str | None = None) -> None:
        self.name = validate_secret_name(name)
        self._value = value

    def __repr__(self) -> str:
        if self._value is not None:
            return f"Secret(name={self.name!r}, value='[REDACTED]')"
        return f"Secret(name={self.name!r})"

    @staticmethod
    def egress(
        name: str,
        allowed_hosts: Sequence[str],
        *,
        placeholder: str | None = None,
        scope: str | SecretSubstitutionScope | None = None,
        env_var: str | None = None,
    ) -> SecretMount:
        """Build an egress-proxy `SecretMount` (`mode='egress'`)."""
        return SecretMount(
            name=name,
            mode=SecretMountMode.EGRESS,
            allowed_hosts=tuple(allowed_hosts),
            placeholder=placeholder,
            scope=SecretSubstitutionScope.coerce(scope) if scope is not None else None,
            env_var=env_var,
        )

    @staticmethod
    def env(name: str, env_var: str | None = None) -> SecretMount:
        """Build an environment-variable `SecretMount` (`mode='env'`)."""
        return SecretMount(
            name=name,
            mode=SecretMountMode.ENV,
            env_var=env_var,
        )

    @staticmethod
    def put(
        name: str,
        value: str,
        *,
        description: str | None = None,
        allowed_hosts: Sequence[str] | None = None,
        client: Client | None = None,
    ) -> SecretMetadata:
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        return c.put_secret(
            name,
            value,
            description=description,
            allowed_hosts=allowed_hosts,
        )

    @staticmethod
    def get(name: str, *, client: Client | None = None) -> SecretMetadata:
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        return c.get_secret(name)

    @staticmethod
    def list(
        *,
        cursor: str | None = None,
        limit: int | None = None,
        client: Client | None = None,
    ) -> SecretListResponse:
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        return c.list_secrets(cursor=cursor, limit=limit)

    @staticmethod
    def delete(name: str, *, client: Client | None = None) -> DeletedResponse:
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        return c.delete_secret(name)
