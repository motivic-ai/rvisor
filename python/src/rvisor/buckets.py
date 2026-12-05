"""Cloud object-storage bucket mount definitions (`#2898`)."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
from typing import Any, Mapping

from .secrets import validate_secret_name


class BucketProvider(str, Enum):
    """Cloud object storage provider (`s3`, `r2`, or `gcs`)."""

    S3 = "s3"
    R2 = "r2"
    GCS = "gcs"

    @classmethod
    def coerce(cls, value: str | BucketProvider) -> BucketProvider:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid BucketProvider {value!r} (expected 's3', 'r2', or 'gcs')")
        normalized = value.strip()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(f"invalid BucketProvider {value!r} (expected 's3', 'r2', or 'gcs')")


class BucketMountMode(str, Enum):
    """Access mode for a mounted cloud bucket (`ro` or `rw`)."""

    RO = "ro"
    RW = "rw"

    @classmethod
    def coerce(cls, value: str | BucketMountMode) -> BucketMountMode:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid BucketMountMode {value!r} (expected 'ro' or 'rw')")
        normalized = value.strip()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(f"invalid BucketMountMode {value!r} (expected 'ro' or 'rw')")


def _validate_non_empty_trimmed(value: str, label: str) -> str:
    if not isinstance(value, str) or not value.strip() or any(
        ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value
    ):
        raise ValueError(
            f"bucket {label} must be non-empty and must not contain control characters"
        )
    return value.strip()


@dataclass(frozen=True)
class CloudBucketMount:
    """S3 / R2 / GCS bucket mount attached to `CreateSandboxRequest`."""

    provider: BucketProvider
    bucket: str
    mount_path: str
    prefix: str | None = None
    mode: BucketMountMode | None = None
    endpoint: str | None = None
    region: str | None = None
    credentials_secret: str | None = None

    def __post_init__(self) -> None:
        object.__setattr__(self, "provider", BucketProvider.coerce(self.provider))
        if self.mode is not None:
            object.__setattr__(self, "mode", BucketMountMode.coerce(self.mode))
        self.validate()

    @classmethod
    def s3(
        cls,
        bucket: str,
        mount_path: str,
        *,
        prefix: str | None = None,
        mode: str | BucketMountMode | None = None,
        endpoint: str | None = None,
        region: str | None = None,
        credentials_secret: str | None = None,
    ) -> CloudBucketMount:
        return cls(
            provider=BucketProvider.S3,
            bucket=bucket,
            mount_path=mount_path,
            prefix=prefix,
            mode=BucketMountMode.coerce(mode) if mode is not None else None,
            endpoint=endpoint,
            region=region,
            credentials_secret=credentials_secret,
        )

    @classmethod
    def r2(
        cls,
        bucket: str,
        mount_path: str,
        *,
        prefix: str | None = None,
        mode: str | BucketMountMode | None = None,
        endpoint: str | None = None,
        region: str | None = None,
        credentials_secret: str | None = None,
    ) -> CloudBucketMount:
        return cls(
            provider=BucketProvider.R2,
            bucket=bucket,
            mount_path=mount_path,
            prefix=prefix,
            mode=BucketMountMode.coerce(mode) if mode is not None else None,
            endpoint=endpoint,
            region=region,
            credentials_secret=credentials_secret,
        )

    @classmethod
    def gcs(
        cls,
        bucket: str,
        mount_path: str,
        *,
        prefix: str | None = None,
        mode: str | BucketMountMode | None = None,
        endpoint: str | None = None,
        region: str | None = None,
        credentials_secret: str | None = None,
    ) -> CloudBucketMount:
        return cls(
            provider=BucketProvider.GCS,
            bucket=bucket,
            mount_path=mount_path,
            prefix=prefix,
            mode=BucketMountMode.coerce(mode) if mode is not None else None,
            endpoint=endpoint,
            region=region,
            credentials_secret=credentials_secret,
        )

    def validate(self) -> None:
        if (
            not isinstance(self.bucket, str)
            or not self.bucket.strip()
            or any(ord(ch) <= 0x20 or ord(ch) == 0x7F for ch in self.bucket)
        ):
            raise ValueError(
                f"invalid bucket name {self.bucket!r}: must be non-empty without whitespace or control chars"
            )
        if not isinstance(self.mount_path, str) or not self.mount_path.startswith("/"):
            raise ValueError(
                f"bucket mount_path {self.mount_path!r} must be an absolute path starting with '/'"
            )
        if any(ch in self.mount_path for ch in ("\x00", "\r", "\n")):
            raise ValueError("bucket mount_path must not contain NUL or newline characters")
        if ".." in self.mount_path.split("/"):
            raise ValueError(
                f"bucket mount_path {self.mount_path!r} must not contain '..' path segments"
            )
        if self.prefix is not None:
            if not isinstance(self.prefix, str) or any(
                ch in self.prefix for ch in ("\x00", "\r", "\n")
            ):
                raise ValueError("bucket prefix must not contain NUL or newline characters")
        if self.endpoint is not None:
            _validate_non_empty_trimmed(self.endpoint, "endpoint")
        if self.region is not None:
            _validate_non_empty_trimmed(self.region, "region")
        if self.credentials_secret is not None:
            cleaned = _validate_non_empty_trimmed(self.credentials_secret, "credentials_secret")
            validate_secret_name(cleaned)

    def to_dict(self) -> dict[str, Any]:
        self.validate()
        out: dict[str, Any] = {
            "provider": self.provider.value,
            "bucket": self.bucket,
            "mount_path": self.mount_path,
        }
        if self.prefix is not None:
            out["prefix"] = self.prefix
        if self.mode is not None:
            out["mode"] = self.mode.value
        if self.endpoint is not None:
            out["endpoint"] = self.endpoint.strip()
        if self.region is not None:
            out["region"] = self.region.strip()
        if self.credentials_secret is not None:
            out["credentials_secret"] = self.credentials_secret.strip()
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> CloudBucketMount:
        provider = data.get("provider")
        bucket = data.get("bucket")
        mount_path = data.get("mount_path")
        if not isinstance(provider, str):
            raise ValueError("missing or invalid 'provider' in CloudBucketMount")
        if not isinstance(bucket, str):
            raise ValueError("missing or invalid 'bucket' in CloudBucketMount")
        if not isinstance(mount_path, str):
            raise ValueError("missing or invalid 'mount_path' in CloudBucketMount")
        raw_mode = data.get("mode")
        return cls(
            provider=BucketProvider.coerce(provider),
            bucket=bucket,
            mount_path=mount_path,
            prefix=data.get("prefix"),
            mode=BucketMountMode.coerce(raw_mode) if raw_mode is not None else None,
            endpoint=data.get("endpoint"),
            region=data.get("region"),
            credentials_secret=data.get("credentials_secret"),
        )
