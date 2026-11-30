"""Zero-dependency HTTP/1.1 client for `rvisor-infra-registry`.

Covers templates (`/v1/templates/<name>`, including M8 U8 `/upgrade`, `/pin`, and
`?min_epoch=&max_epoch=` range resolution), warden builds (`/v1/builds*`, M8 U6),
retained snapshots (`/v1/snapshots/<id>`), snapshot families (`/v1/families*`),
working-set prefetch profiles (`/v1/profiles`), and garbage collection
(`/v1/gc/run`, `/v1/gc/families/run`).
"""

from __future__ import annotations

from dataclasses import dataclass
import json
from typing import Any, Mapping
import urllib.parse

from .errors import (
    ApiError,
    ConfigurationError,
    NotFoundError,
    TransportError,
    UnsupportedOperationError,
)
from .transport import HttpTransport, RawHttpResponse


def validate_segment(value: str, field_name: str = "segment") -> str:
    """Validate a single URL path segment against empty values, dot segments,
    control characters, whitespace, and URL delimiters."""
    if not isinstance(value, str):
        raise ValueError(f"{field_name} must be a str, got {type(value).__name__}")
    if not value:
        raise ValueError(f"{field_name} must not be empty")
    if value in (".", ".."):
        raise ValueError(f"{field_name} must not be '.' or '..'")
    for ch in value:
        code = ord(ch)
        if code <= 0x20 or code >= 0x7F or ch in "/\\?#%&":
            raise ValueError(f"{field_name} contains forbidden URL character: {value!r}")
    return value


def _validate_blob_id(value: str, field_name: str = "blob_id") -> str:
    if not isinstance(value, str):
        raise ValueError(f"{field_name} must be a str, got {type(value).__name__}")
    if not value:
        raise ValueError(f"{field_name} must not be empty")
    if value in (".", "..") or ".." in value:
        raise ValueError(f"{field_name} must not contain '..'")
    for ch in value:
        code = ord(ch)
        if code <= 0x20 or code >= 0x7F or ch in "\\?#%&":
            raise ValueError(f"{field_name} contains forbidden URL character: {value!r}")
    return value


def _validate_non_empty_no_ctrl(value: str, field_name: str) -> str:
    if not isinstance(value, str):
        raise ValueError(f"{field_name} must be a str, got {type(value).__name__}")
    if not value:
        raise ValueError(f"{field_name} must not be empty")
    for ch in value:
        code = ord(ch)
        if code < 0x20 or code == 0x7F:
            raise ValueError(f"{field_name} contains control characters")
    return value


def _validate_uint(value: int, field_name: str, *, min_value: int = 0, max_value: int | None = None) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(f"{field_name} must be an integer, got {type(value).__name__}")
    if value < min_value:
        raise ValueError(f"{field_name} must be >= {min_value}, got {value}")
    if max_value is not None and value > max_value:
        raise ValueError(f"{field_name} must be <= {max_value}, got {value}")
    return value


def _validate_family_id(family_id: int) -> int:
    return _validate_uint(family_id, "family_id", min_value=1, max_value=(1 << 64) - 1)


def _quote_component(value: str) -> str:
    return urllib.parse.quote(value, safe="-_.~")


def _expect_dict(data: Any, label: str) -> Mapping[str, Any]:
    if not isinstance(data, Mapping):
        raise TransportError(f"expected JSON object for {label}, got {type(data).__name__}")
    return data


def _req_str(obj: Mapping[str, Any], key: str) -> str:
    val = obj.get(key)
    if not isinstance(val, str):
        raise TransportError(f"missing or non-string field {key!r}")
    return val


def _opt_str(obj: Mapping[str, Any], key: str) -> str | None:
    val = obj.get(key)
    if val is None:
        return None
    if not isinstance(val, str):
        raise TransportError(f"field {key!r} must be a string or null")
    return val


def _req_bool(obj: Mapping[str, Any], key: str) -> bool:
    val = obj.get(key)
    if not isinstance(val, bool):
        raise TransportError(f"missing or non-boolean field {key!r}")
    return val


def _req_int(obj: Mapping[str, Any], key: str) -> int:
    val = obj.get(key)
    if isinstance(val, bool) or not isinstance(val, int):
        raise TransportError(f"missing or non-integer field {key!r}")
    return val


def _opt_int(obj: Mapping[str, Any], key: str) -> int | None:
    val = obj.get(key)
    if val is None:
        return None
    if isinstance(val, bool) or not isinstance(val, int):
        raise TransportError(f"field {key!r} must be an integer or null")
    return val


# ---------------------------------------------------------------------------
# Response dataclasses
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class PinnedManifest:
    """Pinned `(schema_epoch, manifest)` entry on a `TemplateEntry`."""

    schema_epoch: int
    manifest: str

    @classmethod
    def from_dict(cls, data: Any) -> PinnedManifest:
        obj = _expect_dict(data, "PinnedManifest")
        return cls(
            schema_epoch=_req_int(obj, "schema_epoch"),
            manifest=_req_str(obj, "manifest"),
        )


@dataclass(frozen=True)
class TemplateEntry:
    """Response for `POST /v1/templates/<name>` and `GET /v1/templates/<name>`."""

    name: str
    current_manifest: str
    schema_epoch: int
    pinned_manifests: tuple[PinnedManifest, ...]
    shape_class: int | None = None
    min_build: str | None = None

    @classmethod
    def from_dict(cls, data: Any) -> TemplateEntry:
        obj = _expect_dict(data, "TemplateEntry")
        raw_pinned = obj.get("pinned_manifests")
        if not isinstance(raw_pinned, list):
            raise TransportError("TemplateEntry missing list field 'pinned_manifests'")
        return cls(
            name=_req_str(obj, "name"),
            current_manifest=_req_str(obj, "current_manifest"),
            schema_epoch=_req_int(obj, "schema_epoch"),
            pinned_manifests=tuple(PinnedManifest.from_dict(item) for item in raw_pinned),
            shape_class=_opt_int(obj, "shape_class"),
            min_build=_opt_str(obj, "min_build"),
        )


@dataclass(frozen=True)
class TemplateResolution:
    """Response for `GET /v1/templates/<name>?epoch=<u32>`."""

    name: str
    schema_epoch: int
    manifest: str
    shape_class: int | None = None
    min_build: str | None = None

    @classmethod
    def from_dict(cls, data: Any) -> TemplateResolution:
        obj = _expect_dict(data, "TemplateResolution")
        return cls(
            name=_req_str(obj, "name"),
            schema_epoch=_req_int(obj, "schema_epoch"),
            manifest=_req_str(obj, "manifest"),
            shape_class=_opt_int(obj, "shape_class"),
            min_build=_opt_str(obj, "min_build"),
        )


@dataclass(frozen=True)
class DeleteTemplateResponse:
    """Response for `DELETE /v1/templates/<name>`."""

    deleted: bool
    name: str

    @classmethod
    def from_dict(cls, data: Any) -> DeleteTemplateResponse:
        obj = _expect_dict(data, "DeleteTemplateResponse")
        return cls(
            deleted=_req_bool(obj, "deleted"),
            name=_req_str(obj, "name"),
        )


@dataclass(frozen=True)
class RetireTemplateEpochResponse:
    """Response for `DELETE /v1/templates/<name>?epoch=<u32>`."""

    retired: bool
    name: str
    schema_epoch: int

    @classmethod
    def from_dict(cls, data: Any) -> RetireTemplateEpochResponse:
        obj = _expect_dict(data, "RetireTemplateEpochResponse")
        return cls(
            retired=_req_bool(obj, "retired"),
            name=_req_str(obj, "name"),
            schema_epoch=_req_int(obj, "schema_epoch"),
        )


@dataclass(frozen=True)
class BuildEntry:
    """Response for `POST /v1/builds/<version>`, `GET /v1/builds/<version>`, and
    `POST /v1/builds/<version>/active`."""

    build_version: str
    build_index: str
    min_schema_epoch: int
    max_schema_epoch: int
    active: bool

    @classmethod
    def from_dict(cls, data: Any) -> BuildEntry:
        obj = _expect_dict(data, "BuildEntry")
        return cls(
            build_version=_req_str(obj, "build_version"),
            build_index=_req_str(obj, "build_index"),
            min_schema_epoch=_req_int(obj, "min_schema_epoch"),
            max_schema_epoch=_req_int(obj, "max_schema_epoch"),
            active=_req_bool(obj, "active"),
        )


@dataclass(frozen=True)
class BuildListResponse:
    """Response for `GET /v1/builds`."""

    builds: tuple[BuildEntry, ...]

    @classmethod
    def from_dict(cls, data: Any) -> BuildListResponse:
        obj = _expect_dict(data, "BuildListResponse")
        raw = obj.get("builds")
        if not isinstance(raw, list):
            raise TransportError("BuildListResponse missing list field 'builds'")
        return cls(builds=tuple(BuildEntry.from_dict(item) for item in raw))


@dataclass(frozen=True)
class DeleteBuildResponse:
    """Response for `DELETE /v1/builds/<version>`."""

    deleted: bool
    build_version: str

    @classmethod
    def from_dict(cls, data: Any) -> DeleteBuildResponse:
        obj = _expect_dict(data, "DeleteBuildResponse")
        return cls(
            deleted=_req_bool(obj, "deleted"),
            build_version=_req_str(obj, "build_version"),
        )


@dataclass(frozen=True)
class RegistrySnapshot:
    """Response for `POST /v1/snapshots/<id>` and `GET /v1/snapshots/<id>`."""

    snapshot_id: str
    tenant_id: int
    manifest: str
    created_unix_ms: int
    expires_unix_ms: int | None = None

    @classmethod
    def from_dict(cls, data: Any) -> RegistrySnapshot:
        obj = _expect_dict(data, "RegistrySnapshot")
        return cls(
            snapshot_id=_req_str(obj, "snapshot_id"),
            tenant_id=_req_int(obj, "tenant_id"),
            manifest=_req_str(obj, "manifest"),
            created_unix_ms=_req_int(obj, "created_unix_ms"),
            expires_unix_ms=_opt_int(obj, "expires_unix_ms"),
        )


@dataclass(frozen=True)
class DeleteSnapshotResponse:
    """Response for `DELETE /v1/snapshots/<id>`."""

    deleted: bool
    snapshot_id: str

    @classmethod
    def from_dict(cls, data: Any) -> DeleteSnapshotResponse:
        obj = _expect_dict(data, "DeleteSnapshotResponse")
        return cls(
            deleted=_req_bool(obj, "deleted"),
            snapshot_id=_req_str(obj, "snapshot_id"),
        )


@dataclass(frozen=True)
class CreateFamilyResponse:
    """Response for `POST /v1/families`."""

    family_id: int
    base_image: str | None = None

    @classmethod
    def from_dict(cls, data: Any) -> CreateFamilyResponse:
        obj = _expect_dict(data, "CreateFamilyResponse")
        return cls(
            family_id=_req_int(obj, "family_id"),
            base_image=_opt_str(obj, "base_image"),
        )


@dataclass(frozen=True)
class FamilyRecord:
    """Family summary entry returned by `GET /v1/families`."""

    family_id: int
    base_image: str | None
    live_snapshot_count: int
    total_written_bytes: int
    dead_snapshot_bytes: int
    created_unix_ms: int
    earliest_death_ms: int | None = None
    last_death_ms: int | None = None

    @classmethod
    def from_dict(cls, data: Any) -> FamilyRecord:
        obj = _expect_dict(data, "FamilyRecord")
        return cls(
            family_id=_req_int(obj, "family_id"),
            base_image=_opt_str(obj, "base_image"),
            live_snapshot_count=_req_int(obj, "live_snapshot_count"),
            total_written_bytes=_req_int(obj, "total_written_bytes"),
            dead_snapshot_bytes=_req_int(obj, "dead_snapshot_bytes"),
            created_unix_ms=_req_int(obj, "created_unix_ms"),
            earliest_death_ms=_opt_int(obj, "earliest_death_ms"),
            last_death_ms=_opt_int(obj, "last_death_ms"),
        )


@dataclass(frozen=True)
class FamilyListResponse:
    """Response for `GET /v1/families`."""

    count: int
    families: tuple[FamilyRecord, ...]

    @classmethod
    def from_dict(cls, data: Any) -> FamilyListResponse:
        obj = _expect_dict(data, "FamilyListResponse")
        raw = obj.get("families")
        if not isinstance(raw, list):
            raise TransportError("FamilyListResponse missing list field 'families'")
        return cls(
            count=_req_int(obj, "count"),
            families=tuple(FamilyRecord.from_dict(item) for item in raw),
        )


@dataclass(frozen=True)
class FamilySnapshotLease:
    """Response for `POST /v1/families/<id>/snapshots`."""

    family_id: int | None
    snapshot_id: str
    pinned: bool
    pin_count: int
    lease_expires_ms: int
    added_delta_bytes: int

    @classmethod
    def from_dict(cls, data: Any) -> FamilySnapshotLease:
        obj = _expect_dict(data, "FamilySnapshotLease")
        return cls(
            family_id=_opt_int(obj, "family_id"),
            snapshot_id=_req_str(obj, "snapshot_id"),
            pinned=_req_bool(obj, "pinned"),
            pin_count=_req_int(obj, "pin_count"),
            lease_expires_ms=_req_int(obj, "lease_expires_ms"),
            added_delta_bytes=_req_int(obj, "added_delta_bytes"),
        )


@dataclass(frozen=True)
class DropFamilySnapshotResponse:
    """Response for `DELETE /v1/families/<id>/snapshots/<blob_id>`."""

    dropped: bool
    family_id: int
    snapshot_id: str

    @classmethod
    def from_dict(cls, data: Any) -> DropFamilySnapshotResponse:
        obj = _expect_dict(data, "DropFamilySnapshotResponse")
        return cls(
            dropped=_req_bool(obj, "dropped"),
            family_id=_req_int(obj, "family_id"),
            snapshot_id=_req_str(obj, "snapshot_id"),
        )


@dataclass(frozen=True)
class ClearBaseImageResponse:
    """Response for `DELETE /v1/families/<id>/base_image`."""

    family_id: int
    base_image: str | None = None

    @classmethod
    def from_dict(cls, data: Any) -> ClearBaseImageResponse:
        obj = _expect_dict(data, "ClearBaseImageResponse")
        return cls(
            family_id=_req_int(obj, "family_id"),
            base_image=_opt_str(obj, "base_image"),
        )


@dataclass(frozen=True)
class ProfileHint:
    """Response for `PUT /v1/profiles` and `GET /v1/profiles`."""

    target_blob: str
    workload_key: str
    tenant_id: int
    profile_blob_id: str
    hot_set_hint_blob_id: str | None
    generation: int
    lease_expires_ms: int

    @classmethod
    def from_dict(cls, data: Any) -> ProfileHint:
        obj = _expect_dict(data, "ProfileHint")
        return cls(
            target_blob=_req_str(obj, "target_blob"),
            workload_key=_req_str(obj, "workload_key"),
            tenant_id=_req_int(obj, "tenant_id"),
            profile_blob_id=_req_str(obj, "profile_blob_id"),
            hot_set_hint_blob_id=_opt_str(obj, "hot_set_hint_blob_id"),
            generation=_req_int(obj, "generation"),
            lease_expires_ms=_req_int(obj, "lease_expires_ms"),
        )


@dataclass(frozen=True)
class DeleteProfileResponse:
    """Response for `DELETE /v1/profiles`."""

    removed: bool

    @classmethod
    def from_dict(cls, data: Any) -> DeleteProfileResponse:
        obj = _expect_dict(data, "DeleteProfileResponse")
        return cls(removed=_req_bool(obj, "removed"))


@dataclass(frozen=True)
class GcReport:
    """Response for `POST /v1/gc/run`."""

    mark_start_ms: int
    root_count: int
    marked_count: int
    scanned_count: int
    deleted_count: int
    deleted_bytes: int
    skipped_fresh_count: int
    skipped_reserved_count: int
    skipped_version_race_count: int
    dangling_ref_count: int

    @classmethod
    def from_dict(cls, data: Any) -> GcReport:
        obj = _expect_dict(data, "GcReport")
        return cls(
            mark_start_ms=_req_int(obj, "mark_start_ms"),
            root_count=_req_int(obj, "root_count"),
            marked_count=_req_int(obj, "marked_count"),
            scanned_count=_req_int(obj, "scanned_count"),
            deleted_count=_req_int(obj, "deleted_count"),
            deleted_bytes=_req_int(obj, "deleted_bytes"),
            skipped_fresh_count=_req_int(obj, "skipped_fresh_count"),
            skipped_reserved_count=_req_int(obj, "skipped_reserved_count"),
            skipped_version_race_count=_req_int(obj, "skipped_version_race_count"),
            dangling_ref_count=_req_int(obj, "dangling_ref_count"),
        )


@dataclass(frozen=True)
class FailedFamilyGc:
    """Per-family error entry inside `FamilyGcReport`."""

    family_id: int
    error: str

    @classmethod
    def from_dict(cls, data: Any) -> FailedFamilyGc:
        obj = _expect_dict(data, "FailedFamilyGc")
        return cls(
            family_id=_req_int(obj, "family_id"),
            error=_req_str(obj, "error"),
        )


@dataclass(frozen=True)
class FamilyGcReport:
    """Response for `POST /v1/gc/families/run`."""

    dead_families_purged: int
    live_families_swept: int
    blobs_deleted: int
    bytes_deleted: int
    blobs_condemned_to_staging: int
    bytes_condemned_to_staging: int
    metadata_bytes_read: int
    index_blobs_read: int
    max_reclaim_lag_ms: int
    failed_families: tuple[FailedFamilyGc, ...]

    @classmethod
    def from_dict(cls, data: Any) -> FamilyGcReport:
        obj = _expect_dict(data, "FamilyGcReport")
        raw_failed = obj.get("failed_families")
        if not isinstance(raw_failed, list):
            raise TransportError("FamilyGcReport missing list field 'failed_families'")
        return cls(
            dead_families_purged=_req_int(obj, "dead_families_purged"),
            live_families_swept=_req_int(obj, "live_families_swept"),
            blobs_deleted=_req_int(obj, "blobs_deleted"),
            bytes_deleted=_req_int(obj, "bytes_deleted"),
            blobs_condemned_to_staging=_req_int(obj, "blobs_condemned_to_staging"),
            bytes_condemned_to_staging=_req_int(obj, "bytes_condemned_to_staging"),
            metadata_bytes_read=_req_int(obj, "metadata_bytes_read"),
            index_blobs_read=_req_int(obj, "index_blobs_read"),
            max_reclaim_lag_ms=_req_int(obj, "max_reclaim_lag_ms"),
            failed_families=tuple(FailedFamilyGc.from_dict(item) for item in raw_failed),
        )


# ---------------------------------------------------------------------------
# RegistryClient
# ---------------------------------------------------------------------------


class RegistryClient:
    """Zero-dependency HTTP/1.1 client for `rvisor-infra-registry`."""

    def __init__(
        self,
        base_url: str,
        *,
        api_key: str | None = None,
        timeout: float = 30.0,
        pool_size: int = 16,
        keep_alive: bool = True,
    ) -> None:
        if api_key is not None:
            trimmed = api_key.strip()
            if any(ch in trimmed for ch in ("\r", "\n", "\x00")):
                raise ConfigurationError("API key contains illegal control characters")
            self._api_key: str | None = trimmed or None
        else:
            self._api_key = None
        self._transport = HttpTransport(
            base_url,
            timeout=timeout,
            pool_size=pool_size,
            keep_alive=keep_alive,
        )

    @property
    def base_url(self) -> str:
        return self._transport.base_url

    def close(self) -> None:
        self._transport.close()

    def __enter__(self) -> RegistryClient:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _headers(self, *, has_json_body: bool = False) -> dict[str, str]:
        headers: dict[str, str] = {"Accept": "application/json"}
        if has_json_body:
            headers["Content-Type"] = "application/json"
        if self._api_key is not None:
            headers["Authorization"] = f"Bearer {self._api_key}"
        return headers

    def _request(
        self,
        method: str,
        path: str,
        *,
        json_body: Mapping[str, Any] | None = None,
        idempotent: bool | None = None,
    ) -> RawHttpResponse:
        body_bytes: bytes | None = None
        if json_body is not None:
            body_bytes = json.dumps(json_body, separators=(",", ":")).encode("utf-8")
        resp = self._transport.request(
            method,
            path,
            body=body_bytes,
            headers=self._headers(has_json_body=body_bytes is not None),
            idempotent=idempotent,
        )
        if not (200 <= resp.status < 300):
            self._raise_api_error(resp)
        return resp

    @staticmethod
    def _parse_json(resp: RawHttpResponse) -> Any:
        try:
            text = resp.body.decode("utf-8", errors="strict").strip()
        except UnicodeDecodeError as exc:
            raise TransportError(
                f"non-UTF-8 bytes in HTTP {resp.status} response: {exc}"
            ) from exc
        try:
            return json.loads(text)
        except json.JSONDecodeError as exc:
            raise TransportError(f"invalid JSON in HTTP {resp.status} response: {exc}") from exc

    @staticmethod
    def _raise_api_error(resp: RawHttpResponse) -> None:
        raw_text = resp.body.decode("utf-8", errors="replace").strip()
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
        if resp.status == 404:
            raise NotFoundError(resp.status, message, code=code, body=raw_text)
        if resp.status == 501:
            raise UnsupportedOperationError(resp.status, message, code=code, body=raw_text)
        raise ApiError(resp.status, message, code=code, body=raw_text)

    # -- Health -------------------------------------------------------------

    def healthz(self) -> str:
        """`GET /healthz` — return the plain-text health response body (typically `'ok'`)."""
        resp = self._request("GET", "/healthz")
        return resp.body.decode("utf-8", errors="strict").strip()

    # -- Templates ----------------------------------------------------------

    @staticmethod
    def _build_template_payload(
        manifest: str,
        *,
        schema_epoch: int,
        shape_class: int | None,
        min_build: str | None,
    ) -> dict[str, Any]:
        manifest = _validate_blob_id(manifest, "manifest")
        epoch = _validate_uint(schema_epoch, "schema_epoch", max_value=(1 << 32) - 1)
        payload: dict[str, Any] = {
            "manifest": manifest,
            "schema_epoch": epoch,
        }
        if shape_class is not None:
            payload["shape_class"] = _validate_uint(
                shape_class, "shape_class", max_value=(1 << 32) - 1
            )
        if min_build is not None:
            payload["min_build"] = _validate_non_empty_no_ctrl(min_build, "min_build")
        return payload

    def publish_template(
        self,
        name: str,
        manifest: str,
        *,
        schema_epoch: int = 0,
        shape_class: int | None = None,
        min_build: str | None = None,
    ) -> TemplateEntry:
        """`POST /v1/templates/<name>` — publish or update a template manifest."""
        name = validate_segment(name, "template_name")
        payload = self._build_template_payload(
            manifest,
            schema_epoch=schema_epoch,
            shape_class=shape_class,
            min_build=min_build,
        )
        resp = self._request(
            "POST",
            f"/v1/templates/{name}",
            json_body=payload,
            idempotent=False,
        )
        return TemplateEntry.from_dict(self._parse_json(resp))

    def upgrade_template(
        self,
        name: str,
        manifest: str,
        *,
        schema_epoch: int,
        shape_class: int | None = None,
        min_build: str | None = None,
    ) -> TemplateEntry:
        """`POST /v1/templates/<name>/upgrade` — advance a template to a newer schema epoch,
        pinning the previous current manifest automatically."""
        name = validate_segment(name, "template_name")
        payload = self._build_template_payload(
            manifest,
            schema_epoch=schema_epoch,
            shape_class=shape_class,
            min_build=min_build,
        )
        resp = self._request(
            "POST",
            f"/v1/templates/{name}/upgrade",
            json_body=payload,
            idempotent=False,
        )
        return TemplateEntry.from_dict(self._parse_json(resp))

    def pin_template_manifest(
        self,
        name: str,
        manifest: str,
        *,
        schema_epoch: int,
        shape_class: int | None = None,
        min_build: str | None = None,
    ) -> TemplateEntry:
        """`POST /v1/templates/<name>/pin` — pin an additional schema-epoch manifest on a
        template without changing `current_manifest`."""
        name = validate_segment(name, "template_name")
        payload = self._build_template_payload(
            manifest,
            schema_epoch=schema_epoch,
            shape_class=shape_class,
            min_build=min_build,
        )
        resp = self._request(
            "POST",
            f"/v1/templates/{name}/pin",
            json_body=payload,
            idempotent=False,
        )
        return TemplateEntry.from_dict(self._parse_json(resp))

    def get_template(self, name: str) -> TemplateEntry:
        """`GET /v1/templates/<name>` — fetch the current template entry and pinned epochs."""
        name = validate_segment(name, "template_name")
        resp = self._request("GET", f"/v1/templates/{name}")
        return TemplateEntry.from_dict(self._parse_json(resp))

    def resolve_template(self, name: str, epoch: int) -> TemplateResolution:
        """`GET /v1/templates/<name>?epoch=<u32>` — resolve a template at a specific schema epoch."""
        name = validate_segment(name, "template_name")
        epoch_val = _validate_uint(epoch, "epoch", max_value=(1 << 32) - 1)
        resp = self._request("GET", f"/v1/templates/{name}?epoch={epoch_val}")
        return TemplateResolution.from_dict(self._parse_json(resp))

    def resolve_template_epoch_range(
        self,
        name: str,
        min_epoch: int,
        max_epoch: int,
    ) -> TemplateResolution:
        """`GET /v1/templates/<name>?min_epoch=<u32>&max_epoch=<u32>` — resolve the highest-epoch
        template manifest compatible with `[min_epoch, max_epoch]`."""
        name = validate_segment(name, "template_name")
        min_val = _validate_uint(min_epoch, "min_epoch", max_value=(1 << 32) - 1)
        max_val = _validate_uint(max_epoch, "max_epoch", max_value=(1 << 32) - 1)
        if min_val > max_val:
            raise ValueError(f"min_epoch ({min_val}) must be <= max_epoch ({max_val})")
        resp = self._request(
            "GET",
            f"/v1/templates/{name}?min_epoch={min_val}&max_epoch={max_val}",
        )
        return TemplateResolution.from_dict(self._parse_json(resp))

    def delete_template(self, name: str) -> DeleteTemplateResponse:
        """`DELETE /v1/templates/<name>` — delete a template and all its pinned epochs."""
        name = validate_segment(name, "template_name")
        resp = self._request("DELETE", f"/v1/templates/{name}")
        return DeleteTemplateResponse.from_dict(self._parse_json(resp))

    def retire_template_epoch(self, name: str, epoch: int) -> RetireTemplateEpochResponse:
        """`DELETE /v1/templates/<name>?epoch=<u32>` — retire a single pinned schema epoch."""
        name = validate_segment(name, "template_name")
        epoch_val = _validate_uint(epoch, "epoch", max_value=(1 << 32) - 1)
        resp = self._request("DELETE", f"/v1/templates/{name}?epoch={epoch_val}")
        return RetireTemplateEpochResponse.from_dict(self._parse_json(resp))

    # -- Warden Builds (M8 U6) ----------------------------------------------

    def list_builds(self) -> BuildListResponse:
        """`GET /v1/builds` — list all registered warden builds."""
        resp = self._request("GET", "/v1/builds")
        return BuildListResponse.from_dict(self._parse_json(resp))

    def register_build(
        self,
        version: str,
        build_index: str,
        min_schema_epoch: int,
        max_schema_epoch: int,
        *,
        active: bool = True,
    ) -> BuildEntry:
        """`POST /v1/builds/<version>` — register or update a warden build entry."""
        ver = validate_segment(version, "build_version")
        idx = _validate_blob_id(build_index, "build_index")
        min_ep = _validate_uint(min_schema_epoch, "min_schema_epoch", max_value=(1 << 32) - 1)
        max_ep = _validate_uint(max_schema_epoch, "max_schema_epoch", max_value=(1 << 32) - 1)
        if min_ep > max_ep:
            raise ValueError(
                f"min_schema_epoch ({min_ep}) must be <= max_schema_epoch ({max_ep})"
            )
        if not isinstance(active, bool):
            raise ValueError("active must be a bool")
        payload = {
            "build_index": idx,
            "min_schema_epoch": min_ep,
            "max_schema_epoch": max_ep,
            "active": active,
        }
        resp = self._request(
            "POST",
            f"/v1/builds/{ver}",
            json_body=payload,
            idempotent=False,
        )
        return BuildEntry.from_dict(self._parse_json(resp))

    def get_build(self, version: str) -> BuildEntry:
        """`GET /v1/builds/<version>` — fetch a registered warden build entry."""
        ver = validate_segment(version, "build_version")
        resp = self._request("GET", f"/v1/builds/{ver}")
        return BuildEntry.from_dict(self._parse_json(resp))

    def set_build_active(self, version: str, active: bool) -> BuildEntry:
        """`POST /v1/builds/<version>/active` — toggle whether a build is active for GC pinning."""
        ver = validate_segment(version, "build_version")
        if not isinstance(active, bool):
            raise ValueError("active must be a bool")
        resp = self._request(
            "POST",
            f"/v1/builds/{ver}/active",
            json_body={"active": active},
            idempotent=False,
        )
        return BuildEntry.from_dict(self._parse_json(resp))

    def delete_build(self, version: str) -> DeleteBuildResponse:
        """`DELETE /v1/builds/<version>` — delete a warden build entry."""
        ver = validate_segment(version, "build_version")
        resp = self._request("DELETE", f"/v1/builds/{ver}")
        return DeleteBuildResponse.from_dict(self._parse_json(resp))

    # -- Retained Snapshots -------------------------------------------------

    def register_snapshot(
        self,
        snapshot_id: str,
        manifest: str,
        *,
        tenant_id: int | None = None,
        created_unix_ms: int | None = None,
        expires_unix_ms: int | None = None,
    ) -> RegistrySnapshot:
        """`POST /v1/snapshots/<id>` — register or update a retained snapshot."""
        sid = validate_segment(snapshot_id, "snapshot_id")
        manifest = _validate_blob_id(manifest, "manifest")
        payload: dict[str, Any] = {"manifest": manifest}
        if tenant_id is not None:
            payload["tenant_id"] = _validate_uint(tenant_id, "tenant_id")
        if created_unix_ms is not None:
            payload["created_unix_ms"] = _validate_uint(created_unix_ms, "created_unix_ms")
        if expires_unix_ms is not None:
            payload["expires_unix_ms"] = _validate_uint(expires_unix_ms, "expires_unix_ms")
        resp = self._request(
            "POST",
            f"/v1/snapshots/{sid}",
            json_body=payload,
            idempotent=False,
        )
        return RegistrySnapshot.from_dict(self._parse_json(resp))

    def get_snapshot(self, snapshot_id: str) -> RegistrySnapshot:
        """`GET /v1/snapshots/<id>` — fetch a retained snapshot entry."""
        sid = validate_segment(snapshot_id, "snapshot_id")
        resp = self._request("GET", f"/v1/snapshots/{sid}")
        return RegistrySnapshot.from_dict(self._parse_json(resp))

    def delete_snapshot(self, snapshot_id: str) -> DeleteSnapshotResponse:
        """`DELETE /v1/snapshots/<id>` — delete a retained snapshot entry."""
        sid = validate_segment(snapshot_id, "snapshot_id")
        resp = self._request("DELETE", f"/v1/snapshots/{sid}")
        return DeleteSnapshotResponse.from_dict(self._parse_json(resp))

    # -- Families -----------------------------------------------------------

    def create_family(self, *, base_image: str | None = None) -> CreateFamilyResponse:
        """`POST /v1/families` — create a new snapshot family, optionally pinning `base_image`."""
        payload: dict[str, Any] = {}
        if base_image is not None:
            payload["base_image"] = _validate_blob_id(base_image, "base_image")
        resp = self._request("POST", "/v1/families", json_body=payload, idempotent=False)
        return CreateFamilyResponse.from_dict(self._parse_json(resp))

    def list_families(self) -> FamilyListResponse:
        """`GET /v1/families` — list all snapshot families."""
        resp = self._request("GET", "/v1/families")
        return FamilyListResponse.from_dict(self._parse_json(resp))

    def register_family_snapshot(
        self,
        family_id: int,
        snapshot_id: str,
        *,
        pinned: bool = False,
        ttl_ms: int | None = None,
        added_delta_bytes: int = 0,
    ) -> FamilySnapshotLease:
        """`POST /v1/families/<id>/snapshots` — register a pinned or leased snapshot in a family."""
        fid = _validate_family_id(family_id)
        sid = _validate_blob_id(snapshot_id, "snapshot_id")
        if not isinstance(pinned, bool):
            raise ValueError("pinned must be a bool")
        if not pinned and ttl_ms is None:
            raise ValueError("ttl_ms is required when pinned is False")
        delta = _validate_uint(added_delta_bytes, "added_delta_bytes")
        payload: dict[str, Any] = {
            "snapshot_id": sid,
            "pinned": pinned,
        }
        if ttl_ms is not None:
            payload["ttl_ms"] = _validate_uint(ttl_ms, "ttl_ms")
        if delta != 0:
            payload["added_delta_bytes"] = delta
        resp = self._request(
            "POST",
            f"/v1/families/{fid}/snapshots",
            json_body=payload,
            idempotent=False,
        )
        return FamilySnapshotLease.from_dict(self._parse_json(resp))

    def drop_family_snapshot(
        self,
        family_id: int,
        snapshot_id: str,
    ) -> DropFamilySnapshotResponse:
        """`DELETE /v1/families/<id>/snapshots/<blob_id>` — drop a snapshot from a family."""
        fid = _validate_family_id(family_id)
        sid = _validate_blob_id(snapshot_id, "snapshot_id")
        encoded = _quote_component(sid)
        resp = self._request("DELETE", f"/v1/families/{fid}/snapshots/{encoded}")
        return DropFamilySnapshotResponse.from_dict(self._parse_json(resp))

    def clear_family_base_image(self, family_id: int) -> ClearBaseImageResponse:
        """`DELETE /v1/families/<id>/base_image` — clear a lost base image pin from a family."""
        fid = _validate_family_id(family_id)
        resp = self._request("DELETE", f"/v1/families/{fid}/base_image")
        return ClearBaseImageResponse.from_dict(self._parse_json(resp))

    # -- Working-Set Prefetch Profiles --------------------------------------

    def put_profile(
        self,
        target_blob: str,
        workload_key: str,
        tenant_id: int,
        profile_blob_id: str,
        ttl_ms: int,
        *,
        hot_set_hint_blob_id: str | None = None,
        generation: int = 1,
    ) -> ProfileHint:
        """`PUT /v1/profiles` — attach or update a tenant-isolated leased profile hint."""
        target = _validate_blob_id(target_blob, "target_blob")
        wk = _validate_non_empty_no_ctrl(workload_key, "workload_key")
        tid = _validate_uint(tenant_id, "tenant_id")
        prof = _validate_blob_id(profile_blob_id, "profile_blob_id")
        ttl = _validate_uint(ttl_ms, "ttl_ms")
        gen = _validate_uint(generation, "generation", max_value=(1 << 32) - 1)
        payload: dict[str, Any] = {
            "target_blob": target,
            "workload_key": wk,
            "tenant_id": tid,
            "profile_blob_id": prof,
            "generation": gen,
            "ttl_ms": ttl,
        }
        if hot_set_hint_blob_id is not None:
            payload["hot_set_hint_blob_id"] = _validate_blob_id(
                hot_set_hint_blob_id, "hot_set_hint_blob_id"
            )
        resp = self._request("PUT", "/v1/profiles", json_body=payload)
        return ProfileHint.from_dict(self._parse_json(resp))

    def get_profile(
        self,
        target_blob: str,
        workload_key: str,
        tenant_id: int,
    ) -> ProfileHint:
        """`GET /v1/profiles?target_blob=<hex>&workload_key=<str>&tenant_id=<u64>`."""
        path = self._profile_query_path(target_blob, workload_key, tenant_id)
        resp = self._request("GET", path)
        return ProfileHint.from_dict(self._parse_json(resp))

    def delete_profile(
        self,
        target_blob: str,
        workload_key: str,
        tenant_id: int,
    ) -> DeleteProfileResponse:
        """`DELETE /v1/profiles?target_blob=<hex>&workload_key=<str>&tenant_id=<u64>`."""
        path = self._profile_query_path(target_blob, workload_key, tenant_id)
        resp = self._request("DELETE", path)
        return DeleteProfileResponse.from_dict(self._parse_json(resp))

    @staticmethod
    def _profile_query_path(target_blob: str, workload_key: str, tenant_id: int) -> str:
        target = _validate_blob_id(target_blob, "target_blob")
        wk = _validate_non_empty_no_ctrl(workload_key, "workload_key")
        tid = _validate_uint(tenant_id, "tenant_id")
        return (
            f"/v1/profiles?target_blob={_quote_component(target)}"
            f"&workload_key={_quote_component(wk)}"
            f"&tenant_id={tid}"
        )

    # -- Garbage Collection -------------------------------------------------

    def run_gc(self) -> GcReport:
        """`POST /v1/gc/run` — trigger a global mark-and-sweep garbage collection pass."""
        resp = self._request("POST", "/v1/gc/run", idempotent=False)
        return GcReport.from_dict(self._parse_json(resp))

    def run_family_gc(self) -> FamilyGcReport:
        """`POST /v1/gc/families/run` — trigger a family-scoped garbage collection pass."""
        resp = self._request("POST", "/v1/gc/families/run", idempotent=False)
        return FamilyGcReport.from_dict(self._parse_json(resp))
