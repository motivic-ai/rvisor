"""JobGroup gang scheduling, locality affinity, and GPU topology affinity (`#2901`)."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import re
from typing import TYPE_CHECKING, Any, Mapping, Sequence

from .ids import ID_PREFIX_GROUP, validate_opaque_id
from .types import (
    GpuConstraint,
    JobRuntime,
    JobTier,
    _opt_bool,
    _opt_int,
    _opt_str,
    _opt_worker_id,
    validate_job_id,
    validate_regions,
)

if TYPE_CHECKING:
    from .client import Client

MAX_GROUP_WORLD_SIZE: int = 256
MAX_GROUP_NAME_LEN: int = 63
DEFAULT_GROUP_MASTER_PORT: int = 29_500
GROUP_MESH_DNS_SUFFIX: str = "mesh.rvisor.internal"

_GROUP_NAME_RE = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\Z")


class GroupPlacementMode(str, Enum):
    """Placement atomicity mode for a `JobGroup`."""

    INDEPENDENT = "independent"
    GANG = "gang"

    @classmethod
    def coerce(cls, value: str | GroupPlacementMode) -> GroupPlacementMode:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid GroupPlacementMode {value!r}")
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid GroupPlacementMode {value!r} (expected 'independent' or 'gang')"
        )


class GroupLocality(str, Enum):
    """Topology / locality constraint for placing members of a `JobGroup`."""

    NONE = "none"
    SAME_HOST = "same_host"
    SAME_AZ = "same_az"
    SPREAD = "spread"

    @classmethod
    def coerce(cls, value: str | GroupLocality) -> GroupLocality:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid GroupLocality {value!r}")
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid GroupLocality {value!r} (expected 'none', 'same_host', 'same_az', or 'spread')"
        )


class GroupFateSharing(str, Enum):
    """Failure / preemption fate-sharing policy across members of a `JobGroup`."""

    INDEPENDENT = "independent"
    TERMINATE_GROUP = "terminate_group"
    CHECKPOINT_RESTART = "checkpoint_restart"

    @classmethod
    def coerce(cls, value: str | GroupFateSharing) -> GroupFateSharing:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid GroupFateSharing {value!r}")
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid GroupFateSharing {value!r} "
            "(expected 'independent', 'terminate_group', or 'checkpoint_restart')"
        )


class GpuInterconnectTier(str, Enum):
    """Highest GPU-to-GPU interconnect tier available on a worker host."""

    NONE = "none"
    PCIE = "pcie"
    NVLINK = "nvlink"
    NVSWITCH = "nvswitch"
    NVLINK_FABRIC = "nvlink_fabric"

    @classmethod
    def coerce(cls, value: str | GpuInterconnectTier) -> GpuInterconnectTier:
        if isinstance(value, cls):
            return value
        if not isinstance(value, str):
            raise ValueError(f"invalid GpuInterconnectTier {value!r}")
        normalized = value.strip().lower()
        for member in cls:
            if member.value == normalized:
                return member
        raise ValueError(
            f"invalid GpuInterconnectTier {value!r} "
            "(expected 'none', 'pcie', 'nvlink', 'nvswitch', or 'nvlink_fabric')"
        )


def validate_group_id(group_id: str, label: str = "group_id") -> str:
    """Validate an opaque `group-*` identifier."""
    if not isinstance(group_id, str):
        raise ValueError(f"invalid {label} {group_id!r} (expected group-* string)")
    return validate_opaque_id(ID_PREFIX_GROUP, group_id)


def is_valid_group_name(name: str) -> bool:
    """Return `True` if `name` is a valid DNS-label-safe `JobGroup` name."""
    if not isinstance(name, str):
        return False
    return bool(_GROUP_NAME_RE.match(name))


def group_member_alias(rank: int) -> str:
    """Deterministic DNS alias for a `JobGroup` member rank (`'rank-<rank>'`)."""
    return f"rank-{rank}"


def group_master_addr(name: str) -> str:
    """Deterministic mesh DNS name of rank 0 (`'rank-0.<name>.mesh.rvisor.internal'`)."""
    return f"rank-0.{name}.{GROUP_MESH_DNS_SUFFIX}"


def group_rendezvous_env(
    group_id: str,
    name: str,
    rank: int,
    world_size: int,
    master_port: int = DEFAULT_GROUP_MASTER_PORT,
) -> dict[str, str]:
    """Deterministic rendezvous environment variables injected into each `JobGroup` member."""
    return {
        "RVISOR_GROUP_ID": group_id,
        "RVISOR_RANK": str(rank),
        "RVISOR_WORLD_SIZE": str(world_size),
        "RVISOR_MASTER_ADDR": group_master_addr(name),
        "RVISOR_MASTER_PORT": str(master_port),
    }


@dataclass(frozen=True)
class GpuAffinitySpec:
    """GPU topology & locality affinity requirements for multi-GPU `JobGroup` scheduling."""

    min_interconnect: GpuInterconnectTier = GpuInterconnectTier.NONE
    require_same_az: bool = False
    require_same_nvlink_fabric: bool = False
    require_single_nvlink_island: bool = False
    min_nvlink_links_per_gpu: int = 0

    def __post_init__(self) -> None:
        tier = GpuInterconnectTier.coerce(self.min_interconnect)
        object.__setattr__(self, "min_interconnect", tier)
        if (
            isinstance(self.min_nvlink_links_per_gpu, bool)
            or not isinstance(self.min_nvlink_links_per_gpu, int)
            or not (0 <= self.min_nvlink_links_per_gpu <= 65_535)
        ):
            raise ValueError(
                f"min_nvlink_links_per_gpu must be in 0..=65535, got {self.min_nvlink_links_per_gpu!r}"
            )
        if self.require_same_nvlink_fabric and tier == GpuInterconnectTier.NONE:
            raise ValueError(
                "gpu_affinity.require_same_nvlink_fabric requires min_interconnect != 'none'"
            )

    def to_dict(self) -> dict[str, Any]:
        return {
            "min_interconnect": self.min_interconnect.value,
            "require_same_az": bool(self.require_same_az),
            "require_same_nvlink_fabric": bool(self.require_same_nvlink_fabric),
            "require_single_nvlink_island": bool(self.require_single_nvlink_island),
            "min_nvlink_links_per_gpu": int(self.min_nvlink_links_per_gpu),
        }

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> GpuAffinitySpec:
        if not isinstance(data, Mapping):
            raise ValueError("gpu_affinity must be a mapping")
        raw_tier = data.get("min_interconnect", "none")
        tier = GpuInterconnectTier.coerce(raw_tier if raw_tier is not None else "none")
        min_links = _opt_int(data, "min_nvlink_links_per_gpu")
        return cls(
            min_interconnect=tier,
            require_same_az=bool(_opt_bool(data, "require_same_az") or False),
            require_same_nvlink_fabric=bool(
                _opt_bool(data, "require_same_nvlink_fabric") or False
            ),
            require_single_nvlink_island=bool(
                _opt_bool(data, "require_single_nvlink_island") or False
            ),
            min_nvlink_links_per_gpu=0 if min_links is None else min_links,
        )


@dataclass(frozen=True)
class JobGroupMember:
    """One ranked member of a `JobGroup`."""

    rank: int
    job_id: str
    state: str
    worker_id: str | None = None
    region: str | None = None
    alias: str = ""

    def __post_init__(self) -> None:
        if isinstance(self.rank, bool) or not isinstance(self.rank, int) or not (0 <= self.rank <= 65_535):
            raise ValueError(f"invalid member rank {self.rank!r}")
        validate_job_id(self.job_id)
        if not self.alias:
            object.__setattr__(self, "alias", group_member_alias(self.rank))

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "rank": self.rank,
            "job_id": self.job_id,
            "alias": self.alias,
            "state": self.state,
        }
        if self.worker_id is not None:
            out["worker_id"] = self.worker_id
        if self.region is not None:
            out["region"] = self.region
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> JobGroupMember:
        if not isinstance(data, Mapping):
            raise ValueError("JobGroupMember must be a mapping")
        rank = _opt_int(data, "rank")
        if rank is None:
            raise ValueError("JobGroupMember missing 'rank'")
        raw_job_id = _opt_str(data, "job_id")
        if not raw_job_id:
            raise ValueError("JobGroupMember missing 'job_id'")
        alias = _opt_str(data, "alias")
        if not alias:
            raise ValueError("JobGroupMember missing 'alias'")
        return cls(
            rank=rank,
            job_id=validate_job_id(raw_job_id),
            state=_opt_str(data, "state") or "unknown",
            worker_id=_opt_worker_id(data, "worker_id"),
            region=_opt_str(data, "region"),
            alias=alias,
        )


@dataclass(frozen=True)
class JobGroupInfo:
    """Structured metadata returned for a `JobGroup` by `/v1/job-groups`."""

    id: str
    name: str
    state: str
    world_size: int
    placement: GroupPlacementMode = GroupPlacementMode.GANG
    locality: GroupLocality = GroupLocality.NONE
    anti_affinity_host: bool = False
    fate_sharing: GroupFateSharing = GroupFateSharing.INDEPENDENT
    gpu_affinity: GpuAffinitySpec | None = None
    master_addr: str = ""
    master_port: int = DEFAULT_GROUP_MASTER_PORT
    placed_region: str | None = None
    members: tuple[JobGroupMember, ...] = ()
    created_unix_ms: int = 0
    updated_unix_ms: int = 0

    def __post_init__(self) -> None:
        validate_group_id(self.id)
        if not self.master_addr:
            object.__setattr__(self, "master_addr", group_master_addr(self.name))

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "id": self.id,
            "name": self.name,
            "state": self.state,
            "world_size": self.world_size,
            "placement": self.placement.value,
            "locality": self.locality.value,
            "anti_affinity_host": bool(self.anti_affinity_host),
            "fate_sharing": self.fate_sharing.value,
            "master_addr": self.master_addr,
            "master_port": self.master_port,
            "members": [m.to_dict() for m in self.members],
            "created_unix_ms": self.created_unix_ms,
            "updated_unix_ms": self.updated_unix_ms,
        }
        if self.gpu_affinity is not None:
            out["gpu_affinity"] = self.gpu_affinity.to_dict()
        if self.placed_region is not None:
            out["placed_region"] = self.placed_region
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> JobGroupInfo:
        if not isinstance(data, Mapping):
            raise ValueError("JobGroupInfo must be a mapping")
        raw_id = _opt_str(data, "id")
        if not raw_id:
            raise ValueError("JobGroupInfo missing 'id'")
        group_id = validate_group_id(raw_id)
        name = _opt_str(data, "name")
        if not name:
            raise ValueError("JobGroupInfo missing 'name'")
        world_size = _opt_int(data, "world_size")
        if world_size is None:
            raise ValueError("JobGroupInfo missing 'world_size'")
        raw_placement = _opt_str(data, "placement")
        placement = (
            GroupPlacementMode.coerce(raw_placement)
            if raw_placement is not None
            else GroupPlacementMode.GANG
        )
        raw_locality = _opt_str(data, "locality")
        locality = (
            GroupLocality.coerce(raw_locality)
            if raw_locality is not None
            else GroupLocality.NONE
        )
        raw_fate = _opt_str(data, "fate_sharing")
        fate_sharing = (
            GroupFateSharing.coerce(raw_fate)
            if raw_fate is not None
            else GroupFateSharing.INDEPENDENT
        )
        raw_gpu_aff = data.get("gpu_affinity")
        gpu_affinity = (
            GpuAffinitySpec.from_dict(raw_gpu_aff)
            if isinstance(raw_gpu_aff, Mapping)
            else None
        )
        raw_members = data.get("members")
        members: list[JobGroupMember] = []
        if raw_members is not None:
            if not isinstance(raw_members, list):
                raise ValueError("JobGroupInfo.members must be a list")
            members = [JobGroupMember.from_dict(m) for m in raw_members]
        master_port = _opt_int(data, "master_port")
        created_unix_ms = _opt_int(data, "created_unix_ms")
        updated_unix_ms = _opt_int(data, "updated_unix_ms")
        return cls(
            id=group_id,
            name=name,
            state=_opt_str(data, "state") or "unknown",
            world_size=world_size,
            placement=placement,
            locality=locality,
            anti_affinity_host=bool(_opt_bool(data, "anti_affinity_host") or False),
            fate_sharing=fate_sharing,
            gpu_affinity=gpu_affinity,
            master_addr=_opt_str(data, "master_addr") or group_master_addr(name),
            master_port=DEFAULT_GROUP_MASTER_PORT if master_port is None else master_port,
            placed_region=_opt_str(data, "placed_region"),
            members=tuple(members),
            created_unix_ms=0 if created_unix_ms is None else created_unix_ms,
            updated_unix_ms=0 if updated_unix_ms is None else updated_unix_ms,
        )


@dataclass(frozen=True)
class JobGroupListResponse:
    """Response payload for `GET /v1/job-groups`."""

    items: tuple[JobGroupInfo, ...] = ()
    next_cursor: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "items": [g.to_dict() for g in self.items],
        }
        if self.next_cursor is not None:
            out["next_cursor"] = self.next_cursor
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> JobGroupListResponse:
        if not isinstance(data, Mapping):
            raise ValueError("JobGroupListResponse must be a mapping")
        raw_items = data.get("items")
        if not isinstance(raw_items, list):
            raise ValueError("JobGroupListResponse missing 'items' list")
        items = tuple(JobGroupInfo.from_dict(g) for g in raw_items)
        return cls(
            items=items,
            next_cursor=_opt_str(data, "next_cursor"),
        )


@dataclass(frozen=True)
class DeleteJobGroupResponse:
    """Uniform response payload for `DELETE /v1/job-groups/<group_id>`."""

    deleted: bool
    id: str

    def __post_init__(self) -> None:
        validate_group_id(self.id)

    def to_dict(self) -> dict[str, Any]:
        return {"deleted": bool(self.deleted), "id": self.id}

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> DeleteJobGroupResponse:
        if not isinstance(data, Mapping):
            raise ValueError("DeleteJobGroupResponse must be a mapping")
        deleted = _opt_bool(data, "deleted")
        if deleted is None:
            raise ValueError("DeleteJobGroupResponse missing 'deleted'")
        raw_id = _opt_str(data, "id")
        if not raw_id:
            raise ValueError("DeleteJobGroupResponse missing 'id'")
        return cls(deleted=deleted, id=validate_group_id(raw_id))


def build_create_job_group_payload(
    name: str,
    world_size: int,
    *,
    image: str,
    placement: str | GroupPlacementMode = GroupPlacementMode.GANG,
    locality: str | GroupLocality = GroupLocality.NONE,
    anti_affinity_host: bool = False,
    fate_sharing: str | GroupFateSharing = GroupFateSharing.INDEPENDENT,
    gpu: GpuConstraint | str | None = None,
    gpu_affinity: GpuAffinitySpec | Mapping[str, Any] | None = None,
    master_port: int | None = None,
    regions: Sequence[str] | None = None,
    region_fallback: bool | None = None,
    command: Sequence[str] | None = None,
    vcpus: float | None = None,
    ram_mib: int | None = None,
    tier: str | JobTier = JobTier.ON_DEMAND,
    runtime: str | JobRuntime | None = None,
    env: Mapping[str, str] | None = None,
    labels: Mapping[str, str] | None = None,
    wait: bool | None = None,
    wait_timeout_ms: int | None = None,
) -> dict[str, Any]:
    """Validate and build the JSON request payload for `POST /v1/job-groups`."""
    if not is_valid_group_name(name):
        raise ValueError(
            f"invalid job group name {name!r}: must be 1..={MAX_GROUP_NAME_LEN} "
            "ASCII [a-z0-9-] without leading/trailing '-'"
        )
    if (
        isinstance(world_size, bool)
        or not isinstance(world_size, int)
        or not (1 <= world_size <= MAX_GROUP_WORLD_SIZE)
    ):
        raise ValueError(
            f"world_size must be an integer in 1..={MAX_GROUP_WORLD_SIZE}, got {world_size!r}"
        )
    if not isinstance(image, str) or not image.strip():
        raise ValueError("image must be a non-empty string")

    placement_enum = GroupPlacementMode.coerce(placement)
    locality_enum = GroupLocality.coerce(locality)
    fate_enum = GroupFateSharing.coerce(fate_sharing)
    if (
        locality_enum == GroupLocality.SAME_HOST
        and anti_affinity_host
        and world_size > 1
    ):
        raise ValueError(
            "anti_affinity_host conflicts with locality='same_host' when world_size > 1"
        )

    if master_port is not None:
        if (
            isinstance(master_port, bool)
            or not isinstance(master_port, int)
            or not (1 <= master_port <= 65_535)
        ):
            raise ValueError(f"master_port must be in 1..=65535, got {master_port!r}")

    eff_gpu_affinity: GpuAffinitySpec | None = None
    if gpu_affinity is not None:
        if isinstance(gpu_affinity, GpuAffinitySpec):
            eff_gpu_affinity = gpu_affinity
        elif isinstance(gpu_affinity, Mapping):
            eff_gpu_affinity = GpuAffinitySpec.from_dict(gpu_affinity)
        else:
            raise ValueError(f"invalid gpu_affinity {gpu_affinity!r}")

    tier_enum = JobTier.coerce(tier)
    payload: dict[str, Any] = {
        "name": name,
        "image": image,
        "world_size": world_size,
        "tier": tier_enum.value,
        "placement": placement_enum.value,
        "locality": locality_enum.value,
        "anti_affinity_host": bool(anti_affinity_host),
        "fate_sharing": fate_enum.value,
    }
    if runtime is not None:
        payload["runtime"] = JobRuntime.coerce(runtime).value
    if command is not None:
        if isinstance(command, (str, bytes)):
            raise ValueError("command must be a sequence of strings, not a bare string/bytes")
        payload["command"] = [str(a) for a in command]
    if gpu is not None:
        if isinstance(gpu, str):
            kind, count = (gpu.split(":", 1)[0], int(gpu.split(":", 1)[1])) if ":" in gpu else (gpu, 1)
            gpu_obj = GpuConstraint(kind=kind, count=count)
        elif isinstance(gpu, GpuConstraint):
            gpu_obj = gpu
        else:
            raise ValueError(f"invalid gpu {gpu!r}")
        payload["gpu"] = {"kind": gpu_obj.kind, "count": gpu_obj.count}
    if vcpus is not None:
        if isinstance(vcpus, bool) or not isinstance(vcpus, (int, float)) or float(vcpus) <= 0:
            raise ValueError(f"vcpus must be a positive number, got {vcpus!r}")
        payload["vcpus"] = float(vcpus)
    if ram_mib is not None:
        if isinstance(ram_mib, bool) or not isinstance(ram_mib, int) or ram_mib <= 0:
            raise ValueError(f"ram_mib must be a positive integer, got {ram_mib!r}")
        payload["ram_mib"] = ram_mib
    if env is not None:
        payload["env"] = {str(k): str(v) for k, v in env.items()}
    if labels is not None:
        payload["labels"] = {str(k): str(v) for k, v in labels.items()}
    if regions is not None:
        validated_regions = validate_regions(regions)
        if validated_regions:
            payload["regions"] = validated_regions
    if region_fallback is not None:
        payload["region_fallback"] = bool(region_fallback)
    if wait is not None:
        payload["wait"] = bool(wait)
    if wait_timeout_ms is not None:
        if (
            isinstance(wait_timeout_ms, bool)
            or not isinstance(wait_timeout_ms, int)
            or wait_timeout_ms < 0
            or wait_timeout_ms > 0xFFFF_FFFF_FFFF_FFFF
        ):
            raise ValueError(
                f"wait_timeout_ms must be a non-negative u64 integer, got {wait_timeout_ms!r}"
            )
        payload["wait_timeout_ms"] = wait_timeout_ms
    if eff_gpu_affinity is not None:
        payload["gpu_affinity"] = eff_gpu_affinity.to_dict()
    if master_port is not None:
        payload["master_port"] = master_port
    return payload


class JobGroup:
    """High-level handle for a gang-scheduled `JobGroup` (`#2901`)."""

    def __init__(self, *, client: Client, info: JobGroupInfo) -> None:
        self._client = client
        self._info = info

    @classmethod
    def create(
        cls,
        name: str,
        world_size: int,
        *,
        image: str,
        placement: str | GroupPlacementMode = "gang",
        locality: str | GroupLocality = "none",
        anti_affinity_host: bool = False,
        fate_sharing: str | GroupFateSharing = "independent",
        gpu: GpuConstraint | str | None = None,
        gpu_affinity: GpuAffinitySpec | Mapping[str, Any] | None = None,
        master_port: int | None = None,
        regions: Sequence[str] | None = None,
        region_fallback: bool | None = None,
        command: Sequence[str] | None = None,
        vcpus: float | None = None,
        ram_mib: int | None = None,
        tier: str | JobTier = "on-demand",
        runtime: str | JobRuntime | None = None,
        env: Mapping[str, str] | None = None,
        labels: Mapping[str, str] | None = None,
        wait: bool | None = None,
        wait_timeout_ms: int | None = None,
        idempotency_key: str | None = None,
        client: Client | None = None,
    ) -> JobGroup:
        """Create a new `JobGroup` via `POST /v1/job-groups`."""
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        info = c.create_job_group(
            name=name,
            world_size=world_size,
            image=image,
            placement=placement,
            locality=locality,
            anti_affinity_host=anti_affinity_host,
            fate_sharing=fate_sharing,
            gpu=gpu,
            gpu_affinity=gpu_affinity,
            master_port=master_port,
            regions=regions,
            region_fallback=region_fallback,
            command=command,
            vcpus=vcpus,
            ram_mib=ram_mib,
            tier=tier,
            runtime=runtime,
            env=env,
            labels=labels,
            wait=wait,
            wait_timeout_ms=wait_timeout_ms,
            idempotency_key=idempotency_key,
        )
        return cls(client=c, info=info)

    @classmethod
    def from_id(cls, group_id: str, client: Client | None = None) -> JobGroup:
        """Fetch an existing `JobGroup` by its `group-*` ID."""
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        info = c.get_job_group(group_id)
        return cls(client=c, info=info)

    @classmethod
    def list(
        cls,
        client: Client | None = None,
        *,
        limit: int | None = None,
        cursor: str | None = None,
    ) -> list[JobGroup]:
        """List `JobGroup` handles."""
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        resp = c.list_job_groups(limit=limit, cursor=cursor)
        return [cls(client=c, info=g) for g in resp.items]

    @property
    def info(self) -> JobGroupInfo:
        return self._info

    @property
    def id(self) -> str:
        return self._info.id

    @property
    def name(self) -> str:
        return self._info.name

    @property
    def state(self) -> str:
        return self._info.state

    @property
    def world_size(self) -> int:
        return self._info.world_size

    @property
    def placement(self) -> GroupPlacementMode:
        return self._info.placement

    @property
    def locality(self) -> GroupLocality:
        return self._info.locality

    @property
    def anti_affinity_host(self) -> bool:
        return self._info.anti_affinity_host

    @property
    def fate_sharing(self) -> GroupFateSharing:
        return self._info.fate_sharing

    @property
    def gpu_affinity(self) -> GpuAffinitySpec | None:
        return self._info.gpu_affinity

    @property
    def members(self) -> tuple[JobGroupMember, ...]:
        return self._info.members

    @property
    def master_addr(self) -> str:
        return self._info.master_addr

    @property
    def master_port(self) -> int:
        return self._info.master_port

    @property
    def placed_region(self) -> str | None:
        return self._info.placed_region

    def refresh(self) -> JobGroupInfo:
        """Refresh and return the latest `JobGroupInfo` from the server."""
        self._info = self._client.get_job_group(self._info.id)
        return self._info

    def delete(self) -> DeleteJobGroupResponse:
        """Delete this `JobGroup` (`DELETE /v1/job-groups/<group_id>`)."""
        return self._client.delete_job_group(self._info.id)


__all__ = [
    "DEFAULT_GROUP_MASTER_PORT",
    "DeleteJobGroupResponse",
    "GROUP_MESH_DNS_SUFFIX",
    "GpuAffinitySpec",
    "GpuInterconnectTier",
    "GroupFateSharing",
    "GroupLocality",
    "GroupPlacementMode",
    "JobGroup",
    "JobGroupInfo",
    "JobGroupListResponse",
    "JobGroupMember",
    "MAX_GROUP_NAME_LEN",
    "MAX_GROUP_WORLD_SIZE",
    "build_create_job_group_payload",
    "group_master_addr",
    "group_member_alias",
    "group_rendezvous_env",
    "is_valid_group_name",
    "validate_group_id",
]
