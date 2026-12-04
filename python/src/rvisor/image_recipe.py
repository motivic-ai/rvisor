"""Language-agnostic multi-stage ImageRecipe DAG builder and typed BuildKit mounts.

Matches `crates/rvisor-image` (`recipe.rs` and `mounts.rs`) canonical Dockerfile
rendering, mount flag syntax, base URI conventions, and validation rules, and
emits canonical `POST /v1/image-builds` JSON payloads.
"""

from __future__ import annotations

from dataclasses import KW_ONLY, dataclass, replace
import json
import math
import re
from typing import Any, Literal, Mapping, Sequence

CacheSharing = Literal["shared", "private", "locked"]
BuildTier = Literal["spot", "on-demand", "batch"]

RVISOR_BLOB_BASE_PREFIX = "rvisor-blob://"
RVISOR_IMAGE_BASE_PREFIX = "rvisor-image://"
RVISOR_SNAP_ID_BASE_PREFIX = "rvisor-snap-id://"
RVISOR_SNAP_NAME_BASE_PREFIX = "rvisor-snap-name://"

_VALID_CACHE_SHARING = frozenset(("shared", "private", "locked"))
_VALID_BUILD_TIERS = frozenset(("spot", "on-demand", "batch"))
_U32_MAX = (1 << 32) - 1
_U64_MAX = (1 << 64) - 1
_STAGE_NAME_RE = re.compile(r"\A[A-Za-z0-9][A-Za-z0-9_.-]*\Z")
_FROM_LINE_RE = re.compile(
    r"^\s*FROM\s+(?:--platform=\S+\s+)?(?P<base>\S+)(?:\s+AS\s+(?P<stage>\S+))?\s*$",
    re.IGNORECASE,
)


def _has_ascii_control(val: str) -> bool:
    return any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in val)


def _has_ascii_whitespace(val: str) -> bool:
    return any(ch in (" ", "\t", "\n", "\r", "\x0b", "\x0c") for ch in val)


def _normalize_abs_mount_path(raw: str, field: str) -> str:
    if not isinstance(raw, str) or not raw:
        raise ValueError(f"RUN --mount `{field}` path cannot be empty")
    if "\x00" in raw or "," in raw or _has_ascii_whitespace(raw) or _has_ascii_control(raw):
        raise ValueError(
            f"RUN --mount `{field}` path {raw!r} must not contain NUL, commas, whitespace, or control bytes"
        )
    if not raw.startswith("/"):
        raise ValueError(f"RUN --mount `{field}` path {raw!r} must be absolute")
    segs: list[str] = []
    for seg in raw.split("/"):
        if seg in ("", "."):
            continue
        if seg == "..":
            raise ValueError(
                f"RUN --mount `{field}` path {raw!r} must not contain `..` traversal"
            )
        segs.append(seg)
    return "/" if not segs else "/" + "/".join(segs)


def _normalize_source_path(raw: str) -> str:
    if not isinstance(raw, str) or not raw:
        raise ValueError("RUN --mount `source` path cannot be empty")
    if "\x00" in raw or "," in raw or _has_ascii_whitespace(raw) or _has_ascii_control(raw):
        raise ValueError(
            f"RUN --mount `source` path {raw!r} must not contain NUL, commas, whitespace, or control bytes"
        )
    is_abs = raw.startswith("/")
    segs: list[str] = []
    for seg in raw.split("/"):
        if seg in ("", "."):
            continue
        if seg == "..":
            raise ValueError(
                f"RUN --mount `source` path {raw!r} must not contain `..` traversal"
            )
        segs.append(seg)
    if is_abs:
        return "/" if not segs else "/" + "/".join(segs)
    return "." if not segs else "/".join(segs)


def _validate_mount_token(val: str, field: str) -> None:
    if not isinstance(val, str) or not val:
        raise ValueError(f"RUN --mount `{field}` cannot be empty")
    if "\x00" in val or "," in val or _has_ascii_whitespace(val) or _has_ascii_control(val):
        raise ValueError(
            f"RUN --mount `{field}` value {val!r} must not contain NUL, commas, whitespace, or control bytes"
        )


def _parse_octal_mode(mode: str | int) -> int:
    if isinstance(mode, bool):
        raise ValueError(f"invalid octal mode {mode!r} in RUN --mount")
    if isinstance(mode, int):
        if mode < 0 or mode > 0o7777:
            raise ValueError(f"cache mount mode {oct(mode)} exceeds valid range 0o0000..=0o7777")
        return mode
    if not isinstance(mode, str) or not mode or any(ch not in "01234567" for ch in mode):
        raise ValueError(f"invalid octal mode {mode!r} in RUN --mount")
    parsed = int(mode, 8)
    if parsed > 0o7777:
        raise ValueError(f"octal mode {mode!r} exceeds maximum 0o7777 in RUN --mount")
    return parsed


def _parse_byte_size(val: str | int) -> int:
    if isinstance(val, bool):
        raise ValueError(f"invalid byte size {val!r} in RUN --mount")
    if isinstance(val, int):
        if val < 0 or val > _U64_MAX:
            raise ValueError(f"out-of-range byte size {val!r} in RUN --mount")
        return val
    if not isinstance(val, str):
        raise ValueError(f"invalid byte size {val!r} in RUN --mount")
    trimmed = val.strip()
    if not trimmed:
        raise ValueError("RUN --mount `size` cannot be empty")
    digit_end = 0
    while digit_end < len(trimmed) and trimmed[digit_end].isascii() and trimmed[digit_end].isdigit():
        digit_end += 1
    if digit_end == 0:
        raise ValueError(f"invalid byte size {val!r} in RUN --mount")
    num = int(trimmed[:digit_end])
    suffix = trimmed[digit_end:].lower()
    multipliers = {
        "": 1,
        "b": 1,
        "k": 1024,
        "kb": 1024,
        "kib": 1024,
        "m": 1024 * 1024,
        "mb": 1024 * 1024,
        "mib": 1024 * 1024,
        "g": 1024 * 1024 * 1024,
        "gb": 1024 * 1024 * 1024,
        "gib": 1024 * 1024 * 1024,
    }
    if suffix not in multipliers:
        raise ValueError(f"unsupported byte size suffix {suffix!r} in RUN --mount size {val!r}")
    total = num * multipliers[suffix]
    if total > _U64_MAX:
        raise ValueError(f"byte size {val!r} overflows u64 in RUN --mount")
    return total


def _validate_u32(val: int, field: str) -> None:
    if isinstance(val, bool) or not isinstance(val, int) or val < 0 or val > _U32_MAX:
        raise ValueError(f"invalid u32 value {val!r} for RUN --mount option `{field}`")


def _validate_stage_name(name: str, idx: int) -> None:
    if not isinstance(name, str) or not _STAGE_NAME_RE.match(name):
        raise ValueError(f"stage {idx} has invalid stage name {name!r}")


def _validate_base_token(val: str, kind: str, stage_label: str) -> None:
    if not isinstance(val, str) or not val or "\x00" in val or _has_ascii_whitespace(val) or _has_ascii_control(val):
        raise ValueError(f"stage {stage_label} has invalid {kind} base {val!r}")


def _validate_single_line_non_empty(val: str, label: str, stage_idx: int, step_idx: int) -> None:
    if not isinstance(val, str) or not val.strip():
        raise ValueError(f"stage {stage_idx} step {step_idx} {label} cannot be empty")
    if "\x00" in val or _has_ascii_control(val):
        raise ValueError(
            f"stage {stage_idx} step {step_idx} {label} {val!r} must not contain NUL or control characters"
        )
    if val.rstrip(" \t").endswith("\\"):
        raise ValueError(
            f"stage {stage_idx} step {step_idx} {label} {val!r} must not end with trailing backslash"
        )


def _validate_flag_token(val: str, label: str, stage_idx: int, step_idx: int) -> None:
    if not isinstance(val, str) or not val or "\x00" in val or _has_ascii_whitespace(val) or _has_ascii_control(val):
        raise ValueError(f"stage {stage_idx} step {step_idx} {label} has invalid value {val!r}")


def _validate_platform_str(platform: str, label: str) -> tuple[str, str, str | None]:
    if not isinstance(platform, str) or not platform:
        raise ValueError(f"{label} cannot be empty")
    parts = platform.split("/")
    if len(parts) not in (2, 3):
        raise ValueError(f"{label} {platform!r} must be in `os/arch[/variant]` format")
    for field_name, part in zip(("os", "arch", "variant"), parts):
        if not part or "\x00" in part or _has_ascii_whitespace(part) or _has_ascii_control(part):
            raise ValueError(
                f"{label} {field_name} {part!r} must be non-empty without `/`, whitespace, or control bytes"
            )
    return parts[0], parts[1], parts[2] if len(parts) == 3 else None


def _quote_dockerfile_value(val: str) -> str:
    escaped = val.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def _json_array(items: Sequence[str]) -> str:
    return json.dumps(list(items), separators=(",", ":"))


def _looks_like_external_image_ref(ref: str) -> bool:
    return any(ch in ref for ch in (":", "/", "@"))


@dataclass(frozen=True)
class CacheMount:
    """Typed BuildKit `RUN --mount=type=cache,...` specification."""

    target: str
    _: KW_ONLY
    id: str | None = None
    sharing: CacheSharing = "shared"
    readonly: bool = False
    from_stage: str | None = None
    source: str | None = None
    uid: int | None = None
    gid: int | None = None
    mode: str | int | None = None

    def validate(self) -> None:
        _normalize_abs_mount_path(self.target, "target")
        if self.id is not None:
            _validate_mount_token(self.id, "id")
        if self.sharing not in _VALID_CACHE_SHARING:
            raise ValueError(
                f"invalid cache mount sharing mode {self.sharing!r}: "
                'expected "shared", "private", or "locked"'
            )
        if not isinstance(self.readonly, bool):
            raise ValueError(f"invalid boolean value {self.readonly!r} for `readonly`")
        if self.uid is not None:
            _validate_u32(self.uid, "uid")
        if self.gid is not None:
            _validate_u32(self.gid, "gid")
        if self.mode is not None:
            _parse_octal_mode(self.mode)
        if self.from_stage is not None:
            _validate_mount_token(self.from_stage, "from")
        if self.source is not None:
            _normalize_source_path(self.source)

    def to_mount_flag(self) -> str:
        self.validate()
        norm_target = _normalize_abs_mount_path(self.target, "target")
        resolved_id = norm_target if self.id is None else self.id
        parts = [f"type=cache", f"id={resolved_id}", f"target={norm_target}"]
        if self.sharing != "shared":
            parts.append(f"sharing={self.sharing}")
        if self.readonly:
            parts.append("ro")
        if self.uid is not None:
            parts.append(f"uid={self.uid}")
        if self.gid is not None:
            parts.append(f"gid={self.gid}")
        if self.mode is not None:
            mode_int = _parse_octal_mode(self.mode)
            parts.append(f"mode={mode_int:04o}")
        if self.from_stage is not None:
            parts.append(f"from={self.from_stage}")
        if self.source is not None:
            parts.append(f"source={_normalize_source_path(self.source)}")
        return "--mount=" + ",".join(parts)


@dataclass(frozen=True)
class BindMount:
    """Typed BuildKit `RUN --mount=type=bind,...` specification."""

    target: str
    _: KW_ONLY
    source: str | None = None
    from_stage: str | None = None
    rw: bool = False

    def validate(self) -> None:
        _normalize_abs_mount_path(self.target, "target")
        if self.source is not None:
            _normalize_source_path(self.source)
        if self.from_stage is not None:
            _validate_mount_token(self.from_stage, "from")
        if not isinstance(self.rw, bool):
            raise ValueError(f"invalid boolean value {self.rw!r} for `rw`")

    def to_mount_flag(self) -> str:
        self.validate()
        norm_target = _normalize_abs_mount_path(self.target, "target")
        norm_source = "/" if self.source is None else _normalize_source_path(self.source)
        parts = ["type=bind", f"target={norm_target}", f"source={norm_source}"]
        if self.from_stage is not None:
            parts.append(f"from={self.from_stage}")
        if self.rw:
            parts.append("rw")
        return "--mount=" + ",".join(parts)


@dataclass(frozen=True)
class TmpfsMount:
    """Typed BuildKit `RUN --mount=type=tmpfs,...` specification."""

    target: str
    _: KW_ONLY
    size: str | int | None = None

    def validate(self) -> None:
        _normalize_abs_mount_path(self.target, "target")
        if self.size is not None:
            _parse_byte_size(self.size)

    def to_mount_flag(self) -> str:
        self.validate()
        norm_target = _normalize_abs_mount_path(self.target, "target")
        parts = ["type=tmpfs", f"target={norm_target}"]
        if self.size is not None:
            parts.append(f"size={_parse_byte_size(self.size)}")
        return "--mount=" + ",".join(parts)


@dataclass(frozen=True)
class _CopyStep:
    sources: tuple[str, ...]
    dest: str
    from_stage: str | None = None
    chown: str | None = None
    chmod: str | None = None


@dataclass(frozen=True)
class _RunStep:
    command: str | tuple[str, ...]
    caches: tuple[CacheMount, ...] = ()
    binds: tuple[BindMount, ...] = ()
    tmpfs: tuple[TmpfsMount, ...] = ()
    network: str | None = None


@dataclass(frozen=True)
class _EnvStep:
    pairs: tuple[tuple[str, str], ...]


@dataclass(frozen=True)
class _WorkdirStep:
    path: str


@dataclass(frozen=True)
class _UserStep:
    spec: str


@dataclass(frozen=True)
class _EntrypointStep:
    argv: tuple[str, ...]


@dataclass(frozen=True)
class _CmdStep:
    argv: tuple[str, ...]


@dataclass(frozen=True)
class _LabelStep:
    pairs: tuple[tuple[str, str], ...]


RecipeStep = (
    _CopyStep
    | _RunStep
    | _EnvStep
    | _WorkdirStep
    | _UserStep
    | _EntrypointStep
    | _CmdStep
    | _LabelStep
)


def _normalize_sources(src: str | Sequence[str]) -> tuple[str, ...]:
    if isinstance(src, str):
        return (src,)
    return tuple(src)


def _normalize_kv(
    mapping_or_key: Mapping[str, str] | str,
    value: str | None,
    label: str,
) -> tuple[tuple[str, str], ...]:
    if isinstance(mapping_or_key, Mapping):
        if value is not None:
            raise ValueError(f"{label}: do not pass `value` when passing a mapping")
        return tuple((str(k), str(v)) for k, v in mapping_or_key.items())
    if value is None:
        raise ValueError(f"{label}: `value` is required when passing a single key")
    return ((str(mapping_or_key), str(value)),)


def _normalize_command(cmd: str | Sequence[str]) -> str | tuple[str, ...]:
    if isinstance(cmd, str):
        return cmd
    return tuple(cmd)


@dataclass(frozen=True)
class ImageStage:
    """Immutable single stage in an `ImageRecipe` DAG."""

    base: str
    name: str | None = None
    _: KW_ONLY
    platform: str | None = None
    steps: tuple[RecipeStep, ...] = ()

    @classmethod
    def from_oci(cls, ref: str, *, name: str | None = None, platform: str | None = None) -> ImageStage:
        return cls(base=ref, name=name, platform=platform)

    @classmethod
    def from_scratch(cls, *, name: str | None = None, platform: str | None = None) -> ImageStage:
        return cls(base="scratch", name=name, platform=platform)

    @classmethod
    def from_named_image(
        cls,
        image_name: str,
        *,
        name: str | None = None,
        platform: str | None = None,
    ) -> ImageStage:
        if not image_name:
            raise ValueError("named image cannot be empty")
        return cls(base=f"{RVISOR_IMAGE_BASE_PREFIX}{image_name}", name=name, platform=platform)

    @classmethod
    def from_snapshot(
        cls,
        *,
        snapshot_id: str | None = None,
        snapshot_name: str | None = None,
        name: str | None = None,
        platform: str | None = None,
    ) -> ImageStage:
        base = _snapshot_base_token(snapshot_id=snapshot_id, snapshot_name=snapshot_name)
        return cls(base=base, name=name, platform=platform)

    def named(self, name: str) -> ImageStage:
        return replace(self, name=name)

    def with_platform(self, platform: str) -> ImageStage:
        return replace(self, platform=platform)

    def _append(self, step: RecipeStep) -> ImageStage:
        return replace(self, steps=(*self.steps, step))

    def workdir(self, path: str) -> ImageStage:
        return self._append(_WorkdirStep(path=path))

    def env(self, mapping_or_key: Mapping[str, str] | str, value: str | None = None) -> ImageStage:
        return self._append(_EnvStep(pairs=_normalize_kv(mapping_or_key, value, "ENV")))

    def user(self, spec: str) -> ImageStage:
        return self._append(_UserStep(spec=spec))

    def copy(
        self,
        src: str | Sequence[str],
        dst: str,
        *,
        chown: str | None = None,
        chmod: str | None = None,
    ) -> ImageStage:
        return self._append(
            _CopyStep(
                sources=_normalize_sources(src),
                dest=dst,
                from_stage=None,
                chown=chown,
                chmod=chmod,
            )
        )

    def copy_from(
        self,
        stage: str,
        src: str | Sequence[str],
        dst: str,
        *,
        chown: str | None = None,
        chmod: str | None = None,
    ) -> ImageStage:
        return self._append(
            _CopyStep(
                sources=_normalize_sources(src),
                dest=dst,
                from_stage=stage,
                chown=chown,
                chmod=chmod,
            )
        )

    def run(
        self,
        cmd: str | Sequence[str],
        *,
        caches: Sequence[CacheMount] = (),
        binds: Sequence[BindMount] = (),
        tmpfs: Sequence[TmpfsMount] = (),
        network: str | None = None,
    ) -> ImageStage:
        return self._append(
            _RunStep(
                command=_normalize_command(cmd),
                caches=tuple(caches),
                binds=tuple(binds),
                tmpfs=tuple(tmpfs),
                network=network,
            )
        )

    def entrypoint(self, argv: Sequence[str]) -> ImageStage:
        if isinstance(argv, str):
            raise ValueError("ENTRYPOINT argv must be a sequence of strings, not a bare str")
        return self._append(_EntrypointStep(argv=tuple(argv)))

    def cmd(self, argv: Sequence[str]) -> ImageStage:
        if isinstance(argv, str):
            raise ValueError("CMD argv must be a sequence of strings, not a bare str")
        return self._append(_CmdStep(argv=tuple(argv)))

    def label(self, mapping_or_key: Mapping[str, str] | str, value: str | None = None) -> ImageStage:
        return self._append(_LabelStep(pairs=_normalize_kv(mapping_or_key, value, "LABEL")))

    def to_recipe(self) -> ImageRecipe:
        return ImageRecipe(stages=(self,))


def _snapshot_base_token(*, snapshot_id: str | None, snapshot_name: str | None) -> str:
    if (snapshot_id is None) == (snapshot_name is None):
        raise ValueError("specify exactly one of `snapshot_id` or `snapshot_name`")
    if snapshot_id is not None:
        if not snapshot_id:
            raise ValueError("`snapshot_id` cannot be empty")
        return f"{RVISOR_SNAP_ID_BASE_PREFIX}{snapshot_id}"
    assert snapshot_name is not None
    if not snapshot_name:
        raise ValueError("`snapshot_name` cannot be empty")
    return f"{RVISOR_SNAP_NAME_BASE_PREFIX}{snapshot_name}"


@dataclass(frozen=True)
class ImageRecipe:
    """Immutable fluent multi-stage image DAG builder."""

    stages: tuple[ImageStage, ...] = ()
    _: KW_ONLY
    target_stage: str | None = None
    platform: str | None = None
    build_args: tuple[tuple[str, str], ...] = ()
    raw_dockerfile: str | None = None

    @classmethod
    def from_oci(cls, ref: str, *, stage: str | None = None) -> ImageRecipe:
        return cls(stages=(ImageStage(base=ref, name=stage),))

    @classmethod
    def from_scratch(cls, *, stage: str | None = None) -> ImageRecipe:
        return cls(stages=(ImageStage(base="scratch", name=stage),))

    @classmethod
    def from_named_image(cls, name: str, *, stage: str | None = None) -> ImageRecipe:
        if not name:
            raise ValueError("named image cannot be empty")
        return cls(stages=(ImageStage(base=f"{RVISOR_IMAGE_BASE_PREFIX}{name}", name=stage),))

    @classmethod
    def from_snapshot(
        cls,
        *,
        snapshot_id: str | None = None,
        snapshot_name: str | None = None,
        stage: str | None = None,
    ) -> ImageRecipe:
        base = _snapshot_base_token(snapshot_id=snapshot_id, snapshot_name=snapshot_name)
        return cls(stages=(ImageStage(base=base, name=stage),))

    @classmethod
    def from_dockerfile(cls, dockerfile: str, *, target: str | None = None) -> ImageRecipe:
        return cls(stages=(), target_stage=target, raw_dockerfile=dockerfile)

    def stage(
        self,
        name: str,
        base: str | ImageStage,
        *,
        platform: str | None = None,
    ) -> ImageRecipe:
        self._ensure_structured("stage")
        if isinstance(base, ImageStage):
            existing_names = {s.name.lower() for s in self.stages if s.name is not None}
            if base.name is not None and base.name.lower() in existing_names and base.name.lower() != name.lower():
                new_stage = ImageStage(base=base.name, name=name, platform=platform)
            else:
                new_stage = replace(
                    base,
                    name=name,
                    platform=platform if platform is not None else base.platform,
                )
        else:
            new_stage = ImageStage(base=base, name=name, platform=platform)
        return replace(self, stages=(*self.stages, new_stage))

    def add_stage(self, stage: ImageStage, *, name: str | None = None) -> ImageRecipe:
        self._ensure_structured("add_stage")
        adopted = replace(stage, name=name) if name is not None else stage
        return replace(self, stages=(*self.stages, adopted))

    def with_target(self, stage: str) -> ImageRecipe:
        return replace(self, target_stage=stage)

    def with_platform(self, platform: str) -> ImageRecipe:
        return replace(self, platform=platform)

    def with_build_arg(self, key: str, value: str) -> ImageRecipe:
        updated = dict(self.build_args)
        updated[key] = value
        return replace(self, build_args=tuple(sorted(updated.items())))

    def _ensure_structured(self, op: str) -> None:
        if self.raw_dockerfile is not None:
            raise ValueError(f"cannot call `{op}` on a raw Dockerfile recipe")

    def _update_current_stage(self, fn: Any, op: str) -> ImageRecipe:
        self._ensure_structured(op)
        if not self.stages:
            raise ValueError(f"cannot call `{op}` before adding a stage")
        updated = fn(self.stages[-1])
        return replace(self, stages=(*self.stages[:-1], updated))

    def workdir(self, path: str) -> ImageRecipe:
        return self._update_current_stage(lambda s: s.workdir(path), "workdir")

    def env(self, mapping_or_key: Mapping[str, str] | str, value: str | None = None) -> ImageRecipe:
        return self._update_current_stage(lambda s: s.env(mapping_or_key, value), "env")

    def user(self, spec: str) -> ImageRecipe:
        return self._update_current_stage(lambda s: s.user(spec), "user")

    def copy(
        self,
        src: str | Sequence[str],
        dst: str,
        *,
        chown: str | None = None,
        chmod: str | None = None,
    ) -> ImageRecipe:
        return self._update_current_stage(
            lambda s: s.copy(src, dst, chown=chown, chmod=chmod), "copy"
        )

    def copy_from(
        self,
        stage: str,
        src: str | Sequence[str],
        dst: str,
        *,
        chown: str | None = None,
        chmod: str | None = None,
    ) -> ImageRecipe:
        return self._update_current_stage(
            lambda s: s.copy_from(stage, src, dst, chown=chown, chmod=chmod), "copy_from"
        )

    def run(
        self,
        cmd: str | Sequence[str],
        *,
        caches: Sequence[CacheMount] = (),
        binds: Sequence[BindMount] = (),
        tmpfs: Sequence[TmpfsMount] = (),
        network: str | None = None,
    ) -> ImageRecipe:
        return self._update_current_stage(
            lambda s: s.run(cmd, caches=caches, binds=binds, tmpfs=tmpfs, network=network), "run"
        )

    def entrypoint(self, argv: Sequence[str]) -> ImageRecipe:
        return self._update_current_stage(lambda s: s.entrypoint(argv), "entrypoint")

    def cmd(self, argv: Sequence[str]) -> ImageRecipe:
        return self._update_current_stage(lambda s: s.cmd(argv), "cmd")

    def label(self, mapping_or_key: Mapping[str, str] | str, value: str | None = None) -> ImageRecipe:
        return self._update_current_stage(lambda s: s.label(mapping_or_key, value), "label")

    def validate(self) -> None:
        if self.platform is not None:
            _validate_platform_str(self.platform, "recipe platform")

        if self.raw_dockerfile is not None:
            if not self.raw_dockerfile.strip():
                raise ValueError("Dockerfile recipe cannot be empty")
            if "\x00" in self.raw_dockerfile:
                raise ValueError("Dockerfile recipe must not contain NUL bytes")
            found_from = False
            named_stages: set[str] = set()
            for line in self.raw_dockerfile.splitlines():
                m = _FROM_LINE_RE.match(line)
                if m:
                    found_from = True
                    st = m.group("stage")
                    if st:
                        lower = st.lower()
                        if lower in named_stages:
                            raise ValueError(f"duplicate stage name {st!r} in Dockerfile")
                        named_stages.add(lower)
            if not found_from:
                raise ValueError("Dockerfile recipe must contain at least one FROM instruction")
            if self.target_stage is not None and self.target_stage.lower() not in named_stages:
                raise ValueError(f"target stage {self.target_stage!r} not found in Dockerfile")
            return

        if not self.stages:
            raise ValueError("ImageRecipe must contain at least one stage")

        all_stages: dict[str, int] = {}
        for idx, stage in enumerate(self.stages):
            if stage.name is not None:
                _validate_stage_name(stage.name, idx)
                lower = stage.name.lower()
                if lower in all_stages:
                    raise ValueError(f"duplicate stage name {stage.name!r} in ImageRecipe")
                all_stages[lower] = idx

        if self.target_stage is not None and self.target_stage.lower() not in all_stages:
            raise ValueError(f"target stage {self.target_stage!r} not found in ImageRecipe")

        prior_stages: dict[str, int] = {}
        for idx, stage in enumerate(self.stages):
            stage_label = repr(stage.name) if stage.name is not None else str(idx)
            if stage.platform is not None:
                _validate_platform_str(stage.platform, f"stage {idx} platform")
            _validate_stage_base(stage.base, idx, stage_label, prior_stages, all_stages)
            for step_idx, step in enumerate(stage.steps):
                _validate_step(step, idx, step_idx, prior_stages, all_stages)
            if stage.name is not None:
                prior_stages[stage.name.lower()] = idx

    def referenced_bases(self) -> list[str]:
        seen: set[str] = set()
        out: list[str] = []

        if self.raw_dockerfile is not None:
            prior: set[str] = set()
            for line in self.raw_dockerfile.splitlines():
                m = _FROM_LINE_RE.match(line)
                if not m:
                    continue
                base = m.group("base")
                stage_name = m.group("stage")
                if base.lower() != "scratch" and base.lower() not in prior:
                    if base not in seen:
                        seen.add(base)
                        out.append(base)
                if stage_name:
                    prior.add(stage_name.lower())
            return out

        prior_stages: set[str] = set()
        for stage in self.stages:
            base = stage.base
            if base.lower() != "scratch" and base.lower() not in prior_stages:
                if base not in seen:
                    seen.add(base)
                    out.append(base)
            if stage.name is not None:
                prior_stages.add(stage.name.lower())
        return out

    def to_dockerfile(self) -> str:
        self.validate()
        if self.raw_dockerfile is not None:
            return self.raw_dockerfile if self.raw_dockerfile.endswith("\n") else self.raw_dockerfile + "\n"

        lines: list[str] = []
        for idx, stage in enumerate(self.stages):
            if idx > 0:
                lines.append("")
            header = "FROM "
            if stage.platform is not None:
                header += f"--platform={stage.platform} "
            header += stage.base
            if stage.name is not None:
                header += f" AS {stage.name}"
            lines.append(header)
            for step in stage.steps:
                lines.append(_render_step(step))
        return "\n".join(lines) + "\n"

    def to_build_payload(
        self,
        *,
        context_id: str | None = None,
        name: str | None = None,
        tier: BuildTier = "spot",
        vcpus: float | None = None,
        ram_mib: int | None = None,
        dockerfile_path: str = "Dockerfile",
        no_cache: bool = False,
    ) -> dict[str, Any]:
        """Produce a canonical `POST /v1/image-builds` JSON request payload."""
        self.validate()
        if tier not in _VALID_BUILD_TIERS:
            raise ValueError(
                f"invalid build tier {tier!r}: expected 'spot', 'on-demand', or 'batch'"
            )
        if vcpus is not None:
            if isinstance(vcpus, bool) or not isinstance(vcpus, (int, float)) or not math.isfinite(vcpus) or vcpus <= 0:
                raise ValueError(f"`vcpus` must be a finite positive number, got {vcpus!r}")
        if ram_mib is not None:
            if isinstance(ram_mib, bool) or not isinstance(ram_mib, int) or ram_mib <= 0:
                raise ValueError(f"`ram_mib` must be a positive integer, got {ram_mib!r}")

        payload: dict[str, Any] = {
            "dockerfile_path": dockerfile_path,
            "tier": tier,
        }
        if context_id is not None:
            if not context_id:
                raise ValueError("`context_id` cannot be empty")
            payload["context"] = context_id
        if name is not None:
            if not name:
                raise ValueError("`name` cannot be empty")
            payload["name"] = name
        if vcpus is not None:
            payload["vcpus"] = float(vcpus)
        if ram_mib is not None:
            payload["ram_mib"] = int(ram_mib)
        if self.target_stage is not None:
            payload["target_stage"] = self.target_stage
        if self.build_args:
            payload["build_args"] = dict(self.build_args)
        if self.platform is not None:
            os_name, arch, variant = _validate_platform_str(self.platform, "recipe platform")
            plat_obj: dict[str, str] = {"os": os_name, "architecture": arch}
            if variant is not None:
                plat_obj["variant"] = variant
            payload["platform"] = plat_obj
        if no_cache:
            payload["no_cache"] = True
        return payload


def _validate_stage_base(
    base: str,
    stage_idx: int,
    stage_label: str,
    prior_stages: dict[str, int],
    all_stages: dict[str, int],
) -> None:
    _validate_base_token(base, "base", stage_label)
    lower = base.lower()
    if lower == "scratch":
        return
    for prefix, kind in (
        (RVISOR_BLOB_BASE_PREFIX, "Blob"),
        (RVISOR_IMAGE_BASE_PREFIX, "NamedImage"),
        (RVISOR_SNAP_ID_BASE_PREFIX, "SnapshotId"),
        (RVISOR_SNAP_NAME_BASE_PREFIX, "SnapshotName"),
    ):
        if base.startswith(prefix):
            suffix = base[len(prefix) :]
            _validate_base_token(suffix, kind, stage_label)
            return
    if lower in all_stages:
        target_idx = all_stages[lower]
        if target_idx == stage_idx:
            raise ValueError(f"stage {stage_label} cannot derive from itself")
        if target_idx > stage_idx:
            raise ValueError(
                f"stage {stage_label} cannot derive from later stage {base!r} (forward/cyclic reference)"
            )
        assert lower in prior_stages


def _validate_mount_from_stage(
    from_stage: str,
    stage_idx: int,
    step_idx: int,
    prior_stages: dict[str, int],
    all_stages: dict[str, int],
) -> None:
    lower = from_stage.lower()
    if lower in prior_stages:
        return
    if lower in all_stages:
        target_idx = all_stages[lower]
        raise ValueError(
            f"stage {stage_idx} step {step_idx} mount from={from_stage!r} "
            f"cannot reference current or later stage {target_idx}"
        )
    if not _looks_like_external_image_ref(from_stage):
        raise ValueError(
            f"stage {stage_idx} step {step_idx} mount from={from_stage!r} references unknown stage"
        )


def _validate_command(
    command: str | tuple[str, ...],
    label: str,
    stage_idx: int,
    step_idx: int,
) -> None:
    if isinstance(command, str):
        trimmed = command.strip()
        if not trimmed:
            raise ValueError(f"stage {stage_idx} step {step_idx} {label} shell command cannot be empty")
        if "\x00" in command or _has_ascii_control(command):
            raise ValueError(
                f"stage {stage_idx} step {step_idx} {label} shell command must not contain NUL or control characters"
            )
        if command.rstrip(" \t").endswith("\\"):
            raise ValueError(
                f"stage {stage_idx} step {step_idx} {label} shell command must not end with trailing backslash"
            )
        if label == "RUN" and trimmed.startswith("--"):
            raise ValueError(
                f"stage {stage_idx} step {step_idx} RUN shell command must not start with `--` (use exec form instead)"
            )
        return
    if not command:
        raise ValueError(f"stage {stage_idx} step {step_idx} {label} exec command cannot be empty")
    for arg in command:
        if not isinstance(arg, str) or "\x00" in arg:
            raise ValueError(
                f"stage {stage_idx} step {step_idx} {label} exec argument must not contain NUL bytes"
            )


def _validate_kvs(
    pairs: tuple[tuple[str, str], ...],
    label: str,
    stage_idx: int,
    step_idx: int,
) -> None:
    if not pairs:
        raise ValueError(
            f"stage {stage_idx} step {step_idx} {label} requires at least one key-value pair"
        )
    for key, val in pairs:
        if (
            not key
            or "\x00" in key
            or "=" in key
            or _has_ascii_whitespace(key)
            or _has_ascii_control(key)
        ):
            raise ValueError(f"stage {stage_idx} step {step_idx} {label} has invalid key {key!r}")
        if "\x00" in val or "\n" in val or "\r" in val:
            raise ValueError(
                f"stage {stage_idx} step {step_idx} {label} value for {key!r} must not contain NUL or raw newlines"
            )


def _validate_step(
    step: RecipeStep,
    stage_idx: int,
    step_idx: int,
    prior_stages: dict[str, int],
    all_stages: dict[str, int],
) -> None:
    if isinstance(step, _CopyStep):
        if step.from_stage is not None:
            lower = step.from_stage.lower()
            if lower not in prior_stages:
                if lower in all_stages:
                    target_idx = all_stages[lower]
                    if target_idx == stage_idx:
                        raise ValueError(
                            f"stage {stage_idx} step {step_idx} COPY --from={step.from_stage!r} "
                            "cannot reference its own stage"
                        )
                    raise ValueError(
                        f"stage {stage_idx} step {step_idx} COPY --from={step.from_stage!r} "
                        f"references later stage {target_idx}"
                    )
                raise ValueError(
                    f"stage {stage_idx} step {step_idx} COPY --from={step.from_stage!r} references unknown stage"
                )
        if not step.sources:
            raise ValueError(
                f"stage {stage_idx} step {step_idx} COPY requires at least one source path"
            )
        for src in step.sources:
            _validate_single_line_non_empty(src, "COPY source", stage_idx, step_idx)
        _validate_single_line_non_empty(step.dest, "COPY dest", stage_idx, step_idx)
        if step.chown is not None:
            _validate_flag_token(step.chown, "COPY --chown", stage_idx, step_idx)
        if step.chmod is not None:
            _validate_flag_token(step.chmod, "COPY --chmod", stage_idx, step_idx)
        return

    if isinstance(step, _RunStep):
        _validate_command(step.command, "RUN", stage_idx, step_idx)
        for cache in step.caches:
            cache.validate()
            if cache.from_stage is not None:
                _validate_mount_from_stage(cache.from_stage, stage_idx, step_idx, prior_stages, all_stages)
        for bind in step.binds:
            bind.validate()
            if bind.from_stage is not None:
                _validate_mount_from_stage(bind.from_stage, stage_idx, step_idx, prior_stages, all_stages)
        for tmpfs in step.tmpfs:
            tmpfs.validate()
        if step.network is not None:
            _validate_flag_token(step.network, "RUN --network", stage_idx, step_idx)
        return

    if isinstance(step, _EnvStep):
        _validate_kvs(step.pairs, "ENV", stage_idx, step_idx)
        return
    if isinstance(step, _LabelStep):
        _validate_kvs(step.pairs, "LABEL", stage_idx, step_idx)
        return
    if isinstance(step, _WorkdirStep):
        _validate_single_line_non_empty(step.path, "WORKDIR", stage_idx, step_idx)
        return
    if isinstance(step, _UserStep):
        _validate_single_line_non_empty(step.spec, "USER", stage_idx, step_idx)
        return
    if isinstance(step, _EntrypointStep):
        _validate_command(step.argv, "ENTRYPOINT", stage_idx, step_idx)
        return
    if isinstance(step, _CmdStep):
        _validate_command(step.argv, "CMD", stage_idx, step_idx)
        return


def _render_step(step: RecipeStep) -> str:
    if isinstance(step, _CopyStep):
        parts = ["COPY"]
        if step.from_stage is not None:
            parts.append(f"--from={step.from_stage}")
        if step.chown is not None:
            parts.append(f"--chown={step.chown}")
        if step.chmod is not None:
            parts.append(f"--chmod={step.chmod}")
        parts.append(_json_array((*step.sources, step.dest)))
        return " ".join(parts)

    if isinstance(step, _RunStep):
        parts = ["RUN"]
        for cache in step.caches:
            parts.append(cache.to_mount_flag())
        for bind in step.binds:
            parts.append(bind.to_mount_flag())
        for tmpfs in step.tmpfs:
            parts.append(tmpfs.to_mount_flag())
        if step.network is not None:
            parts.append(f"--network={step.network}")
        if isinstance(step.command, str):
            parts.append(step.command)
        else:
            parts.append(_json_array(step.command))
        return " ".join(parts)

    if isinstance(step, _EnvStep):
        kvs = " ".join(f"{k}={_quote_dockerfile_value(v)}" for k, v in step.pairs)
        return f"ENV {kvs}"

    if isinstance(step, _LabelStep):
        kvs = " ".join(f"{k}={_quote_dockerfile_value(v)}" for k, v in step.pairs)
        return f"LABEL {kvs}"

    if isinstance(step, _WorkdirStep):
        return f"WORKDIR {step.path}"

    if isinstance(step, _UserStep):
        return f"USER {step.spec}"

    if isinstance(step, _EntrypointStep):
        return f"ENTRYPOINT {_json_array(step.argv)}"

    if isinstance(step, _CmdStep):
        return f"CMD {_json_array(step.argv)}"

    raise TypeError(f"unsupported recipe step: {step!r}")


__all__ = [
    "BindMount",
    "BuildTier",
    "CacheMount",
    "CacheSharing",
    "ImageRecipe",
    "ImageStage",
    "RVISOR_BLOB_BASE_PREFIX",
    "RVISOR_IMAGE_BASE_PREFIX",
    "RVISOR_SNAP_ID_BASE_PREFIX",
    "RVISOR_SNAP_NAME_BASE_PREFIX",
    "TmpfsMount",
]
