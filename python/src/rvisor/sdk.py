"""High-level Python SDK surface (`import rvisor`)."""

from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field, replace
from functools import partial
import math
import shlex
import threading
import time
from typing import Any, Callable, Concatenate, Generic, Iterator, Literal, Mapping, ParamSpec, Protocol, Sequence, TypeVar, overload

from .buckets import CloudBucketMount
from .client import Client, generate_request_id, resolve_api_key, resolve_api_url
from .console import ConsoleSession, SandboxOutput
from .console import interact as console_interact
from .exec_handle import ExecHandle
from .fs import SandboxFs
from .rpc import is_rpc_url, resolve_rpc_url
from .secrets import SecretMount
from .compute import (
    AuthMode,
    BalancingPolicy,
    Cron,
    ExposureMode,
    Function,
    FunctionCall,
    FunctionHandle,
    ImageBuildRecipe,
    ImageBuildStep,
    RetryPolicy,
    ScaleFromZeroConfig,
    Server,
    ServiceHandle,
    ServiceSpec,
    Step,
    StepCall,
    StepHandle,
    StepRecord,
    Workflow,
    WorkflowHandle,
    WorkflowRun,
    WorkflowRunStatus,
    _register_compute_frame_getter,
    resolve_effective_tier,
    validate_tier,
)
from .data import (
    ABSENT,
    CasResult,
    Counter,
    Dict,
    DictEntry,
    DictKeysPage,
    DictTxDelete,
    DictTxPut,
    Future,
    FutureControl,
    FutureHandle,
    FutureNotification,
    LeaseHandle,
    LeaseInfo,
    Lock,
    Queue,
    QueueMessage,
    QueuePutResult,
    QueueStats,
    RLock,
    RWLock,
    Ring,
    RingAppendResult,
    RingEntry,
    RingSeekResult,
    RingStats,
    _register_active_frame_getter,
    get_default_data_client,
    reset_default_data_client,
)
from .data_client import DataClient, DataSession
from .errors import (
    ApiError,
    NotFoundError,
    RvisorError,
    TunnelGoneError,
)
from .types import (
    AliasBinding,
    AttachTicket,
    AttachTicketKind,
    AuthModeLiteral,
    CreateMode,
    ExecResult,
    GpuConstraint,
    GuestArch,
    GuestArchLiteral,
    GuestOs,
    GuestOsLiteral,
    JobRuntime,
    JobTier,
    MAX_EXEC_TIMEOUT_MS,
    PreemptionLiteral,
    PreemptionOutcome,
    RuntimeLiteral,
    SandboxExit,
    SandboxInfo,
    SchedulingConstraints,
    Snapshot,
    SnapshotMode,
    SnapshotModeLiteral,
    TerminateResponse,
    TierLiteral,
    TunnelAuth,
    TunnelInfo,
    validate_digest,
    validate_job_id,
    validate_snapshot_id,
)


_T = TypeVar("_T")


@dataclass
class _AppRunFrame:
    """Per-run isolated state for `with app.run():` (thread- and nested-run-safe).

    Both the HTTP control-plane `Client` and binary `RVDT` `DataClient` / `DataSession`
    are initialized lazily on first use, so control-plane-only runs never require
    `RVISOR_DATA_URL` and data-only runs never require `RVISOR_API_URL`.
    """

    app: App
    _client: Client | None = None
    _owns_client: bool = False
    _data_client: DataClient | None = None
    _owns_data_client: bool = False
    _data_session: DataSession | None = None
    _extra_sessions: dict[int, DataSession] = field(default_factory=dict)
    tracked_sandboxes: list[Sandbox] = field(default_factory=list)
    _cleanups: list[Callable[[], None]] = field(default_factory=list)
    lock: threading.Lock = field(default_factory=threading.Lock)

    @property
    def client(self) -> Client:
        return self.get_client()

    def get_client(self) -> Client:
        with self.lock:
            if self._client is None:
                self._client = Client(url=self.app._url, api_key=self.app._api_key)
                self._owns_client = True
            return self._client

    def get_data_client(self) -> DataClient:
        with self.lock:
            if self._data_client is None:
                self._data_client = get_default_data_client(
                    data_url=self.app._data_url,
                    _use_active_frame=False,
                )
                self._owns_data_client = False
            return self._data_client

    def get_data_client_and_session(
        self,
        *,
        need_session: bool = False,
    ) -> tuple[DataClient, int]:
        dc = self.get_data_client()
        if not need_session:
            return dc, 0
        with self.lock:
            if self._data_session is None:
                self._data_session = DataSession(dc, label=f"app:{self.app.name}")
            return dc, self._data_session.session_id

    def get_session_for_client(self, data_client: DataClient) -> int:
        with self.lock:
            if self._data_client is data_client:
                if self._data_session is None:
                    self._data_session = DataSession(
                        data_client, label=f"app:{self.app.name}"
                    )
                return self._data_session.session_id
            key = id(data_client)
            sess = self._extra_sessions.get(key)
            if sess is None:
                sess = DataSession(data_client, label=f"app:{self.app.name}")
                self._extra_sessions[key] = sess
            return sess.session_id

    def close_data_sessions(self) -> None:
        with self.lock:
            primary = self._data_session
            self._data_session = None
            extras = list(self._extra_sessions.values())
            self._extra_sessions.clear()
        for sess in extras:
            try:
                sess.close()
            except RvisorError:
                pass
        if primary is not None:
            try:
                primary.close()
            except RvisorError:
                pass

    def stop_data_session_heartbeats(self) -> None:
        """Stop and join local session heartbeat threads without closing server sessions."""
        with self.lock:
            primary = self._data_session
            self._data_session = None
            extras = list(self._extra_sessions.values())
            self._extra_sessions.clear()
        for sess in extras:
            sess.stop_heartbeat()
        if primary is not None:
            primary.stop_heartbeat()

    def close_owned_clients(self) -> None:
        with self.lock:
            http_client = self._client if self._owns_client else None
            data_client = self._data_client if self._owns_data_client else None
            if self._owns_client:
                self._client = None
            if self._owns_data_client:
                self._data_client = None
        if http_client is not None:
            http_client.close()
        if data_client is not None:
            data_client.close()

    def track(self, sb: Sandbox) -> None:
        with self.lock:
            self.tracked_sandboxes.append(sb)

    def snapshot_tracked(self) -> list[Sandbox]:
        with self.lock:
            return list(self.tracked_sandboxes)

    def register_cleanup(self, cb: Callable[[], None]) -> None:
        with self.lock:
            if cb not in self._cleanups:
                self._cleanups.append(cb)

    def run_cleanups(self) -> None:
        with self.lock:
            cbs = list(reversed(self._cleanups))
            self._cleanups.clear()
        for cb in cbs:
            try:
                cb()
            except Exception:
                pass


# Active `App.run()` frame (isolated per thread / asyncio task / nested block).
_ACTIVE_FRAME: ContextVar[_AppRunFrame | None] = ContextVar("rvisor_active_frame", default=None)
_register_active_frame_getter(_ACTIVE_FRAME.get)
_register_compute_frame_getter(_ACTIVE_FRAME.get)

# Default lazily-cached client keyed by (resolved_url, resolved_api_key) so
# changing RVISOR_API_URL in tests or scripts automatically targets the new server.
_DEFAULT_CLIENT_LOCK = threading.Lock()
_DEFAULT_CLIENT_KEY: tuple[str, str | None] | None = None
_DEFAULT_CLIENT: Client | None = None


def _get_default_client(client: Client | None = None, app: App | None = None) -> Client:
    global _DEFAULT_CLIENT_KEY, _DEFAULT_CLIENT
    if client is not None:
        return client
    frame = _ACTIVE_FRAME.get()
    if frame is not None and (app is None or frame.app is app):
        return frame.client

    explicit_url = app._url if app is not None else None
    url = resolve_api_url(explicit_url)
    key = resolve_api_key(app._api_key if app is not None else None)
    rpc_url = None if explicit_url or is_rpc_url(url) else resolve_rpc_url()
    cache_key = (url, key, rpc_url)
    with _DEFAULT_CLIENT_LOCK:
        if _DEFAULT_CLIENT is not None and _DEFAULT_CLIENT_KEY == cache_key:
            return _DEFAULT_CLIENT
        # Construct the new client BEFORE closing the old one so invalid config
        # never poisons the cached default client.
        new_client = Client(url=url, api_key=key, rpc_url=rpc_url)
        old_client = _DEFAULT_CLIENT
        _DEFAULT_CLIENT = new_client
        _DEFAULT_CLIENT_KEY = cache_key
    if old_client is not None:
        old_client.close()
    return new_client


def reset_default_client() -> None:
    """Close and clear the cached default process-wide HTTP and data clients."""
    global _DEFAULT_CLIENT_KEY, _DEFAULT_CLIENT
    with _DEFAULT_CLIENT_LOCK:
        old = _DEFAULT_CLIENT
        _DEFAULT_CLIENT = None
        _DEFAULT_CLIENT_KEY = None
    if old is not None:
        old.close()
    reset_default_data_client()


@dataclass(frozen=True)
class Image:
    """Image, OCI reference, Dockerfile recipe, cold-boot spec, or snapshot descriptor.

    Supports all 5 explicit constructor kwargs:
    `Image(name=..., oci=..., dockerfile=..., snapshot_id=..., snapshot_name=...)`.
    Image builds default to `tier="spot"`.
    """

    name: str | None = None
    oci: str | None = None
    dockerfile: str | None = None
    snapshot_id: str | None = None
    snapshot_name: str | None = None
    spec_digest: str | None = None
    build_recipe: ImageBuildRecipe | None = None
    tier: JobTier = JobTier.SPOT

    def __post_init__(self) -> None:
        object.__setattr__(self, "tier", JobTier.coerce(self.tier))
        if self.oci is not None:
            trimmed_oci = self.oci.strip()
            if not trimmed_oci:
                raise ValueError("oci image reference must not be empty")
            object.__setattr__(self, "oci", trimmed_oci)
            if self.name is None:
                object.__setattr__(self, "name", trimmed_oci)
        if self.dockerfile is not None and self.build_recipe is None:
            parsed = Image.from_dockerfile(self.dockerfile, name=self.name)
            object.__setattr__(self, "build_recipe", parsed.build_recipe)
            if self.name is None:
                object.__setattr__(self, "name", parsed.name)
        if self.snapshot_id is not None:
            sid = self.snapshot_id.strip()
            if not sid:
                raise ValueError("snapshot_id must not be empty")
            object.__setattr__(self, "snapshot_id", validate_snapshot_id(sid, "snapshot_id"))
        if self.snapshot_name is not None:
            sname = self.snapshot_name.strip()
            if not sname:
                raise ValueError("snapshot_name must not be empty")
            object.__setattr__(self, "snapshot_name", sname)
            if self.name is None:
                object.__setattr__(self, "name", f"snapshot:{sname}")

    @classmethod
    def from_oci(cls, ref: str) -> Image:
        """Reference an OCI registry image (for example, `'ghcr.io/org/app:v1'`)."""
        return cls(oci=ref)

    @classmethod
    def ubuntu_slim(cls, tag: str = "latest") -> Image:
        """Default lightweight Ubuntu image reference."""
        ref = f"ubuntu-slim:{tag}"
        return cls(name=ref, build_recipe=ImageBuildRecipe(base_image=ref))

    @classmethod
    def debian_slim(cls, python_version: str = "3.12") -> Image:
        """Lightweight Debian+Python base image reference."""
        ref = f"python:{python_version}-slim"
        return cls(name=ref, build_recipe=ImageBuildRecipe(base_image=ref))

    @classmethod
    def from_name(cls, ref: str) -> Image:
        """Reference an image by registry name/tag (for example, `'python:3.12-slim'`)."""
        trimmed = ref.strip()
        if not trimmed:
            raise ValueError("image reference must not be empty")
        return cls(name=trimmed, build_recipe=ImageBuildRecipe(base_image=trimmed))

    @classmethod
    def from_dockerfile(
        cls,
        dockerfile: str,
        *,
        name: str | None = None,
        no_cache: bool = False,
    ) -> Image:
        """Create a multi-step build recipe from Dockerfile text (`JobKind::ImageBuild`)."""
        text = dockerfile.strip()
        if not text:
            raise ValueError("dockerfile text must not be empty")
        base = "scratch"
        steps: list[ImageBuildStep] = []
        for raw_line in text.splitlines():
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split(None, 1)
            instr = parts[0].upper()
            arg = parts[1].strip() if len(parts) > 1 else ""
            if instr == "FROM" and base == "scratch" and arg:
                base = arg
            else:
                steps.append(ImageBuildStep(instruction=instr, args=arg, snapshot_mode="delta"))
        return cls(
            name=name or f"dockerfile:{base}",
            dockerfile=text + "\n",
            build_recipe=ImageBuildRecipe(
                base_image=base,
                steps=tuple(steps),
                final_snapshot_mode="full",
                no_cache=no_cache,
                dockerfile_override=text + "\n",
            ),
        )

    def _with_steps(self, extra_steps: Sequence[ImageBuildStep]) -> Image:
        base = (
            self.build_recipe.base_image
            if self.build_recipe is not None
            else (self.name or self.oci or "ubuntu-slim:latest")
        )
        prior = self.build_recipe.steps if self.build_recipe is not None else ()
        no_cache = self.build_recipe.no_cache if self.build_recipe is not None else False
        return Image(
            name=self.name or base,
            oci=self.oci,
            snapshot_id=self.snapshot_id,
            snapshot_name=self.snapshot_name,
            spec_digest=self.spec_digest,
            build_recipe=ImageBuildRecipe(
                base_image=base,
                steps=prior + tuple(extra_steps),
                final_snapshot_mode="full",
                no_cache=no_cache,
            ),
            tier=self.tier,
        )

    def run_commands(self, *commands: str) -> Image:
        """Append shell `RUN` delta-snapshot steps to this image's build recipe."""
        if not commands:
            raise ValueError("run_commands requires at least one command")
        steps: list[ImageBuildStep] = []
        for cmd in commands:
            cleaned = cmd.strip()
            if not cleaned:
                continue
            if "\n" in cleaned or "\r" in cleaned:
                raise ValueError("run_commands entries must not contain embedded newlines")
            steps.append(ImageBuildStep("RUN", cleaned, snapshot_mode="delta"))
        if not steps:
            raise ValueError("run_commands commands must not be blank")
        return self._with_steps(steps)

    def pip_install(self, *packages: str) -> Image:
        """Append a `pip install` delta-snapshot step to this image's build recipe."""
        pkgs: list[str] = []
        for p in packages:
            cleaned = p.strip()
            if not cleaned:
                continue
            if "\n" in cleaned or "\r" in cleaned:
                raise ValueError("pip_install package specs must not contain embedded newlines")
            pkgs.append(shlex.quote(cleaned))
        if not pkgs:
            raise ValueError("pip_install requires at least one package")
        return self._with_steps([ImageBuildStep("RUN", "pip install --no-cache-dir " + " ".join(pkgs))])

    def env(self, variables: Mapping[str, str]) -> Image:
        """Append `ENV` delta-snapshot steps to this image's build recipe."""
        if not variables:
            return self
        steps: list[ImageBuildStep] = []
        for k, v in variables.items():
            if not k or any(ch in k for ch in ("\n", "\r", "=", " ", "\t")):
                raise ValueError(f"invalid ENV variable name: {k!r}")
            if "\n" in v or "\r" in v:
                raise ValueError(f"ENV value for {k!r} must not contain embedded newlines")
            steps.append(ImageBuildStep("ENV", f"{k}={v}"))
        return self._with_steps(steps)

    def copy(self, src: str, dst: str) -> Image:
        """Append a `COPY` delta-snapshot step to this image's build recipe."""
        s = src.strip()
        d = dst.strip()
        if not s or not d:
            raise ValueError("copy requires non-empty src and dst paths")
        if any(ch in s or ch in d for ch in ("\n", "\r")):
            raise ValueError("copy paths must not contain embedded newlines")
        return self._with_steps([ImageBuildStep("COPY", f"{s} {d}")])

    @classmethod
    def cold_boot(
        cls,
        *,
        spec_digest: str,
        name: str | None = None,
    ) -> Image:
        """Construct a cold-boot descriptor referencing a Spec blob (for `bare` runtime)."""
        return cls(
            name=name,
            spec_digest=validate_digest(spec_digest, "spec_digest"),
        )

    @classmethod
    def from_snapshot(cls, snapshot: Snapshot | str) -> Image:
        """Start a new sandbox from an existing `Snapshot` or opaque `snap-*` ID."""
        if isinstance(snapshot, Snapshot):
            sid = validate_snapshot_id(snapshot.id, "snapshot_id")
            return cls(
                name=f"snapshot:{sid}",
                snapshot_id=sid,
            )
        sid = validate_snapshot_id(snapshot, "snapshot_id")
        return cls(name=f"snapshot:{sid}", snapshot_id=sid)


def _resolve_image_args(
    image: Image | Snapshot | str | None,
    *,
    spec_digest: str | None,
) -> tuple[str | None, str | None, str | None]:
    img_name: str | None = None
    snap_id: str | None = None
    s_dig = spec_digest

    if isinstance(image, Snapshot):
        snap_id = validate_snapshot_id(image.id, "snapshot_id")
    elif isinstance(image, Image):
        if image.build_recipe is not None and (
            image.build_recipe.steps or image.build_recipe.dockerfile_override is not None
        ):
            raise NotImplementedError(
                "Image build_recipe cannot be executed directly by Sandbox.create yet; "
                "build the image into a snapshot or registry image first"
            )
        snap_id = image.snapshot_id
        img_name = None if snap_id is not None else (image.name or image.oci)
        s_dig = s_dig or image.spec_digest
    elif isinstance(image, str):
        img_name = image

    return img_name, snap_id, s_dig


class Tunnel:
    """Live handle to a sandbox port tunnel (`/v1/sandboxes/<id>/tunnels/<port>`).

    A handle may be shared between threads; read `.info` to observe several fields consistently.
    `repr()` and `str()` never include the secret `token`.
    """

    def __init__(self, client: Client, job_id: str, info: TunnelInfo) -> None:
        self._client = client
        self._job_id = validate_job_id(job_id)
        self._info = info
        self._stopped = False
        self._lock = threading.Lock()

    @property
    def job_id(self) -> str:
        return self._job_id

    @property
    def info(self) -> TunnelInfo:
        with self._lock:
            return self._info

    @property
    def url(self) -> str:
        with self._lock:
            return self._info.url

    @property
    def hostname(self) -> str:
        with self._lock:
            return self._info.hostname

    @property
    def token(self) -> str | None:
        with self._lock:
            return self._info.token

    @property
    def port(self) -> int:
        with self._lock:
            return self._info.port

    @property
    def tunnel_id(self) -> str:
        with self._lock:
            return self._info.tunnel_id

    @property
    def auth(self) -> TunnelAuth:
        with self._lock:
            return self._info.auth

    @property
    def generation(self) -> int:
        with self._lock:
            return self._info.generation

    @property
    def created_at_unix_ms(self) -> int:
        with self._lock:
            return self._info.created_at_unix_ms

    def stop(self) -> bool:
        """Stop this specific tunnel by its own `tunnel_id`.

        Succeeds quietly and returns `False` when this tunnel is no longer live
        (including when the port now holds a different tunnel or the sandbox is gone).
        """
        with self._lock:
            info = self._info
        try:
            resp = self._client.delete_tunnel(
                self._job_id,
                info.port,
                tunnel_id=info.tunnel_id,
            )
            removed = resp.deleted
        except NotFoundError:
            removed = False
        with self._lock:
            self._stopped = True
        return removed

    def rotate(self) -> Tunnel:
        """Rotate this tunnel's token using its own `tunnel_id` and `generation`,
        updating this handle in place.

        Raises `TunnelGoneError` when this handle was stopped or the tunnel is no longer live.
        """
        with self._lock:
            info = self._info
            if self._stopped:
                raise TunnelGoneError(self._job_id, info.port, info.tunnel_id)
        try:
            updated = self._client.rotate_tunnel(
                self._job_id,
                info.port,
            )
        except NotFoundError as exc:
            raise TunnelGoneError(
                self._job_id,
                info.port,
                info.tunnel_id,
            ) from exc
        if updated.tunnel_id != info.tunnel_id:
            raise TunnelGoneError(
                self._job_id,
                info.port,
                info.tunnel_id,
                replaced_by=updated.tunnel_id,
            )
        with self._lock:
            if self._stopped:
                raise TunnelGoneError(self._job_id, info.port, info.tunnel_id)
            if updated.generation >= self._info.generation:
                self._info = updated
        return self

    def refresh(self) -> Tunnel:
        """Re-read the port and update this handle in place.

        Raises `TunnelGoneError` when this handle was stopped, the port has no tunnel,
        or the port holds a tunnel with a different `tunnel_id`.
        """
        with self._lock:
            info = self._info
            if self._stopped:
                raise TunnelGoneError(self._job_id, info.port, info.tunnel_id)
        try:
            updated = self._client.get_tunnel(self._job_id, info.port)
        except NotFoundError as exc:
            raise TunnelGoneError(
                self._job_id,
                info.port,
                info.tunnel_id,
            ) from exc
        if updated.tunnel_id != info.tunnel_id:
            raise TunnelGoneError(
                self._job_id,
                info.port,
                info.tunnel_id,
                replaced_by=updated.tunnel_id,
            )
        if updated.tunnel_id != info.tunnel_id:
            raise TunnelGoneError(
                self._job_id,
                info.port,
                info.tunnel_id,
                replaced_by=updated.tunnel_id,
            )
        with self._lock:
            if self._stopped:
                raise TunnelGoneError(self._job_id, info.port, info.tunnel_id)
            if updated.generation >= self._info.generation:
                self._info = updated
        return self

    def __repr__(self) -> str:
        with self._lock:
            info = self._info
        return (
            f"Tunnel(job_id={self._job_id!r}, tunnel_id={info.tunnel_id!r}, "
            f"port={info.port}, auth={info.auth.value!r}, "
            f"generation={info.generation}, url={info.url!r})"
        )

    def __str__(self) -> str:
        return self.__repr__()


_ResumeOptions = ParamSpec("_ResumeOptions")


class _ResumeById(Protocol[_ResumeOptions]):
    def __call__(self, job_id: str, *args: _ResumeOptions.args, **kwargs: _ResumeOptions.kwargs) -> Sandbox: ...


class _SandboxResume(Generic[_ResumeOptions]):
    """Bind the same request to a job ID on the class or to the existing handle."""

    def __init__(self, resume: Callable[Concatenate[type[Sandbox], Sandbox | None, str, _ResumeOptions], Sandbox]):
        self._resume = resume

    @overload
    def __get__(self, handle: None, owner: type[Sandbox]) -> _ResumeById[_ResumeOptions]: ...

    @overload
    def __get__(self, handle: Sandbox, owner: type[Sandbox]) -> Callable[_ResumeOptions, Sandbox]: ...

    def __get__(self, handle: Sandbox | None, owner: type[Sandbox]):
        prefix = (owner, None) if handle is None else (owner, handle, handle.id)
        method = partial(self._resume, *prefix)
        method.__doc__ = self._resume.__doc__
        return method


class Sandbox:
    """High-level handle to a running (or exited) rvisor sandbox.

    Supports Modal-style zero-arg construction (`sb = rvisor.Sandbox()`),
    context-manager cleanup (`with rvisor.Sandbox() as sb:`), explicit factory
    methods (`Sandbox.create`, `Sandbox.from_id`, `Sandbox.resume`, `Sandbox.list`),
    and lifecycle operations (`exec`, `pause`, `resume`, `snapshot`, `fork`, `terminate`, `wait`).
    """

    def __init__(
        self,
        *,
        image: Image | Snapshot | str | None = None,
        runtime: RuntimeLiteral | JobRuntime | None = None,
        tier: TierLiteral | JobTier = "on-demand",
        within: float | None = None,
        within_ms: int | None = None,
        preemption_outcome: PreemptionLiteral | PreemptionOutcome | None = None,
        deadline_unix_ms: int | None = None,
        idempotency_key: str | None = None,
        spec_digest: str | None = None,
        command: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        tty: bool | None = None,
        wait: bool = True,
        wait_timeout_ms: int | None = None,
        constraints: SchedulingConstraints | None = None,
        arch: GuestArchLiteral | GuestArch | None = None,
        os: GuestOsLiteral | GuestOs | None = None,
        cpu_caps: Sequence[str] | None = None,
        cpu_perf: float | None = None,
        cpu_class: str | None = None,
        gpu: GpuConstraint | None = None,
        region: str | None = None,
        regions: Sequence[str] | None = None,
        region_fallback: bool | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        disk_mib: int | None = None,
        sensitive: bool | None = None,
        idle_timeout: float | None = None,
        idle_timeout_ms: int | None = None,
        auto_pause: bool | None = None,
        auto_resume: bool | None = None,
        egress_secrets: Sequence[SecretMount] | None = None,
        env_secrets: Sequence[str | SecretMount] | None = None,
        bucket_mounts: Sequence[CloudBucketMount] | None = None,
        app: App | None = None,
        client: Client | None = None,
        _info: SandboxInfo | None = None,
        _track: bool = True,
    ) -> None:
        active_frame = _ACTIVE_FRAME.get()
        resolved_client = _get_default_client(client=client, app=app)
        self._client = resolved_client
        self._app = app if app is not None else (active_frame.app if active_frame is not None else None)
        self._frame: _AppRunFrame | None = (
            active_frame
            if (active_frame is not None and (app is None or active_frame.app is app))
            else None
        )
        self._terminated_locally = False
        self._auto_resume: bool | None = auto_resume

        if _info is not None:
            self._info = _info
        else:
            if within is not None and within_ms is not None:
                raise ValueError("pass either `within` (seconds) or `within_ms`, not both")
            eff_within_ms = (
                max(1, round(float(within) * 1000.0)) if within is not None else within_ms
            )
            if idle_timeout is not None and idle_timeout_ms is not None:
                raise ValueError("pass either `idle_timeout` (seconds) or `idle_timeout_ms`, not both")
            if idle_timeout is not None:
                if (
                    isinstance(idle_timeout, bool)
                    or not isinstance(idle_timeout, (int, float))
                    or not math.isfinite(float(idle_timeout))
                    or float(idle_timeout) <= 0.0
                ):
                    raise ValueError(
                        f"idle_timeout must be a finite positive number of seconds, got {idle_timeout!r}"
                    )
                eff_idle_timeout_ms: int | None = max(1, round(float(idle_timeout) * 1000.0))
            else:
                eff_idle_timeout_ms = idle_timeout_ms
            img_name, snap_id, s_dig = _resolve_image_args(
                image,
                spec_digest=spec_digest,
            )
            if snap_id is not None:
                self._info = self._client.clone_sandbox(
                    snap_id,
                    idempotency_key=idempotency_key,
                    tier=tier,
                    preemption_outcome=preemption_outcome,
                    vcpus=vcpus,
                    vcpus_limit=vcpus_limit,
                    ram_mib=ram_mib,
                    ram_mib_limit=ram_mib_limit,
                    wait=wait,
                    wait_timeout_ms=wait_timeout_ms,
                    constraints=constraints,
                )
            else:
                self._info = self._client.create_sandbox(
                    idempotency_key=idempotency_key,
                    runtime=runtime,
                    spec_digest=s_dig,
                    image=img_name,
                    command=command,
                    env=env,
                    tty=tty,
                    tier=tier,
                    within_ms=eff_within_ms,
                    preemption_outcome=preemption_outcome,
                    deadline_unix_ms=deadline_unix_ms,
                    wait=wait,
                    wait_timeout_ms=wait_timeout_ms,
                    constraints=constraints,
                    arch=arch,
                    os=os,
                    cpu_caps=cpu_caps,
                    cpu_perf=cpu_perf,
                    cpu_class=cpu_class,
                    gpu=gpu,
                    region=region,
                    regions=regions,
                    region_fallback=region_fallback,
                    vcpus=vcpus,
                    vcpus_limit=vcpus_limit,
                    ram_mib=ram_mib,
                    ram_mib_limit=ram_mib_limit,
                    disk_mib=disk_mib,
                    sensitive=sensitive,
                    idle_timeout_ms=eff_idle_timeout_ms,
                    auto_pause=auto_pause,
                    auto_resume=auto_resume,
                    egress_secrets=egress_secrets,
                    env_secrets=env_secrets,
                    bucket_mounts=bucket_mounts,
                )

        if _track and self._frame is not None:
            self._frame.track(self)

    @classmethod
    def create(
        cls,
        *,
        image: Image | Snapshot | str | None = None,
        runtime: RuntimeLiteral | JobRuntime | None = None,
        tier: TierLiteral | JobTier = "on-demand",
        within: float | None = None,
        within_ms: int | None = None,
        preemption_outcome: PreemptionLiteral | PreemptionOutcome | None = None,
        deadline_unix_ms: int | None = None,
        idempotency_key: str | None = None,
        spec_digest: str | None = None,
        command: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        tty: bool | None = None,
        wait: bool = True,
        wait_timeout_ms: int | None = None,
        constraints: SchedulingConstraints | None = None,
        arch: GuestArchLiteral | GuestArch | None = None,
        os: GuestOsLiteral | GuestOs | None = None,
        cpu_caps: Sequence[str] | None = None,
        cpu_perf: float | None = None,
        cpu_class: str | None = None,
        gpu: GpuConstraint | None = None,
        region: str | None = None,
        regions: Sequence[str] | None = None,
        region_fallback: bool | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        disk_mib: int | None = None,
        sensitive: bool | None = None,
        idle_timeout: float | None = None,
        idle_timeout_ms: int | None = None,
        auto_pause: bool | None = None,
        auto_resume: bool | None = None,
        egress_secrets: Sequence[SecretMount] | None = None,
        env_secrets: Sequence[str | SecretMount] | None = None,
        bucket_mounts: Sequence[CloudBucketMount] | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Create and return a new `Sandbox` (ready by default: `wait=True`, `tier='on-demand'`)."""
        return cls(
            image=image,
            runtime=runtime,
            tier=tier,
            within=within,
            within_ms=within_ms,
            preemption_outcome=preemption_outcome,
            deadline_unix_ms=deadline_unix_ms,
            idempotency_key=idempotency_key,
            spec_digest=spec_digest,
            command=command,
            env=env,
            tty=tty,
            wait=wait,
            wait_timeout_ms=wait_timeout_ms,
            constraints=constraints,
            arch=arch,
            os=os,
            cpu_caps=cpu_caps,
            cpu_perf=cpu_perf,
            cpu_class=cpu_class,
            gpu=gpu,
            region=region,
            regions=regions,
            region_fallback=region_fallback,
            vcpus=vcpus,
            vcpus_limit=vcpus_limit,
            ram_mib=ram_mib,
            ram_mib_limit=ram_mib_limit,
            disk_mib=disk_mib,
            sensitive=sensitive,
            idle_timeout=idle_timeout,
            idle_timeout_ms=idle_timeout_ms,
            auto_pause=auto_pause,
            auto_resume=auto_resume,
            egress_secrets=egress_secrets,
            env_secrets=env_secrets,
            bucket_mounts=bucket_mounts,
            app=app,
            client=client,
        )

    @classmethod
    def from_id(
        cls,
        job_id: str,
        *,
        auto_resume: bool | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Attach to an existing sandbox by its job ID (`job-...`).

        Does NOT register the attached sandbox for `App.run()` auto-termination.
        When `auto_resume=True` (or the server reports `auto_resume=True`) and the
        sandbox is stopped/paused, performs a single-shot `resume(wait=True)`.
        """
        c = _get_default_client(client=client)
        info = c.get_sandbox(validate_job_id(job_id))
        sb = cls(client=c, auto_resume=auto_resume, _info=info, _track=False)
        effective = auto_resume if auto_resume is not None else bool(info.auto_resume)
        if effective and info.state.lower() in ("stopped", "paused"):
            sb.resume(wait=True)
        return sb

    @classmethod
    def clone(
        cls,
        snapshot: Snapshot | str,
        *,
        idempotency_key: str | None = None,
        tier: TierLiteral | JobTier = "on-demand",
        preemption_outcome: PreemptionLiteral | PreemptionOutcome | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        wait: bool = True,
        wait_timeout_ms: int | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Clone a new sandbox from a `Snapshot` or opaque `snap-*` ID."""
        snap_id = (
            validate_snapshot_id(snapshot.id, "snapshot_id")
            if isinstance(snapshot, Snapshot)
            else validate_snapshot_id(snapshot, "snapshot_id")
        )
        c = _get_default_client(client=client, app=app)
        info = c.clone_sandbox(
            snap_id,
            idempotency_key=idempotency_key,
            tier=tier,
            preemption_outcome=preemption_outcome,
            vcpus=vcpus,
            vcpus_limit=vcpus_limit,
            ram_mib=ram_mib,
            ram_mib_limit=ram_mib_limit,
            wait=wait,
            wait_timeout_ms=wait_timeout_ms,
        )
        return cls(app=app, client=c, _info=info, _track=True)

    @_SandboxResume
    def resume(
        cls: type[Sandbox],
        handle: Sandbox | None,
        job_id: str,
        *,
        snapshot: Snapshot | str | None = None,
        idempotency_key: str | None = None,
        wait: bool = True,
        wait_timeout_ms: int | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Resume a paused sandbox by ID or resume this handle in place, using its client."""
        snap_id: str | None = None
        if isinstance(snapshot, Snapshot):
            snap_id = validate_snapshot_id(snapshot.id, "snapshot_id")
        elif snapshot is not None:
            snap_id = validate_snapshot_id(snapshot, "snapshot_id")
        if handle is not None:
            if client is not None and client is not handle._client:
                raise ValueError("Use Sandbox.resume(job_id, client=...) to resume with another client")
            if app is not None and app is not handle._app:
                raise ValueError("Use Sandbox.resume(job_id, app=...) to resume in another app")
            client = handle._client
        c = _get_default_client(client=client, app=app)
        info = c.resume_sandbox(
            validate_job_id(job_id),
            snapshot_id=snap_id,
            idempotency_key=idempotency_key,
            wait=wait,
            wait_timeout_ms=wait_timeout_ms,
        )
        if handle is not None:
            handle._info = info
            handle._terminated_locally = False
            return handle
        return cls(app=app, client=c, _info=info, _track=True)

    @classmethod
    def list(cls, *, client: Client | None = None) -> list[Sandbox]:
        """List all sandboxes known to the API server.

        Returned handles are read-only attachments and are NOT registered for
        `App.run()` auto-termination.
        """
        c = _get_default_client(client=client)
        return [cls(client=c, _info=info, _track=False) for info in c.list_sandboxes()]

    @property
    def id(self) -> str:
        """The job identifier in its text form (`job-` and 16 characters)."""
        return self._info.job_id

    @property
    def job_id(self) -> str:
        """Alias for `.id`."""
        return self._info.job_id

    @property
    def info(self) -> SandboxInfo:
        """Last fetched `SandboxInfo`."""
        return self._info

    @property
    def state(self) -> str:
        return self._info.state

    @property
    def runtime(self) -> JobRuntime | None:
        return self._info.runtime

    @property
    def exit(self) -> SandboxExit | None:
        return self._info.exit

    @property
    def last_snapshot(self) -> str | None:
        """Latest stop-snapshot 64-hex manifest digest recorded for this sandbox, if any."""
        return self._info.last_snapshot

    @property
    def fs(self) -> SandboxFs:
        """Direct sandbox filesystem handle (`sb.fs.*`)."""
        return self._client.fs(self._info.job_id)

    @property
    def placed_region(self) -> str | None:
        """Region where the sandbox was actually placed after multi-region fallback (`#2902`)."""
        return self._info.placed_region

    @property
    def idle_timeout_ms(self) -> int | None:
        return self._info.idle_timeout_ms

    @property
    def auto_pause(self) -> bool | None:
        return self._info.auto_pause

    @property
    def auto_resume(self) -> bool | None:
        if self._auto_resume is not None:
            return self._auto_resume
        return self._info.auto_resume

    def _effective_auto_resume(self, override: bool | None = None) -> bool:
        if override is not None:
            return override
        if self._auto_resume is not None:
            return self._auto_resume
        return bool(self._info.auto_resume)

    def ensure_running(self, *, auto_resume: bool | None = None) -> SandboxInfo:
        """Refresh state and, if stopped/paused with `auto_resume` enabled, resume once."""
        info = self.status()
        if self._effective_auto_resume(auto_resume) and info.state.lower() in (
            "stopped",
            "paused",
        ):
            self.resume(wait=True)
        return self._info

    def status(self) -> SandboxInfo:
        """Refresh and return the latest `SandboxInfo` from the server."""
        self._info = self._client.get_sandbox(self._info.job_id)
        return self._info

    def poll(self) -> int | None:
        """Refresh status and return the exit code if exited, else `None`."""
        info = self.status()
        if info.exit is not None:
            return info.exit.exit_code
        return None

    def bind_alias(self, alias: str, *, network_id: int | None = None) -> AliasBinding:
        """Bind a tenant-scoped alias (`PUT /v1/aliases/<alias>`) to this sandbox."""
        from .errors import TransportError
        from .types import validate_path_segment

        seg = validate_path_segment(alias, "alias")
        payload: dict[str, Any] = {"job_id": self._info.job_id}
        if network_id is not None:
            payload["network_id"] = self._client._validate_u64(network_id, "network_id")
        resp = self._client._request("PUT", f"/v1/aliases/{seg}", json_body=payload, idempotent=True)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise TransportError("expected JSON object from PUT /v1/aliases/<alias>")
        return AliasBinding.from_dict(parsed)

    def tunnel(self, port: int, *, public: bool = False) -> Tunnel:
        """Get or create a tunnel exposing `port` (`PUT /v1/sandboxes/<id>/tunnels/<port>`).

        Does not wait for the guest to listen on `port`.
        """
        if not isinstance(public, bool):
            raise TypeError(f"public must be a bool, got {type(public).__name__}")
        auth = TunnelAuth.PUBLIC if public else TunnelAuth.TOKEN
        info = self._client.create_tunnel(self._info.job_id, port, auth=auth)
        return Tunnel(self._client, self._info.job_id, info)

    def tunnels(self) -> list[Tunnel]:
        """List active tunnels on this sandbox (`GET /v1/sandboxes/<id>/tunnels`)."""
        listing = self._client.list_tunnels(self._info.job_id)
        return [Tunnel(self._client, self._info.job_id, info) for info in listing.tunnels]

    def untunnel(self, port: int) -> bool:
        """Stop whatever tunnel is currently on `port` (`DELETE /v1/sandboxes/<id>/tunnels/<port>`)."""
        try:
            resp = self._client.delete_tunnel(self._info.job_id, port)
            return resp.deleted
        except NotFoundError:
            return False

    def exec_start(
        self,
        *cmd: str | Sequence[str],
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout: float | None = None,
        timeout_ms: int | None = None,
        stdin: str | None = None,
        detached: bool = False,
        stream: bool = False,
        max_output_buffer_bytes: int | None = None,
    ) -> ExecHandle:
        """Start a managed background or streaming exec (`POST /v1/sandboxes/{id}/exec/start`)."""
        argv, resolved_timeout_ms = self._parse_exec_cmd_and_timeout(
            cmd, timeout=timeout, timeout_ms=timeout_ms
        )
        return self._client.exec_start(
            self._info.job_id,
            argv,
            env=env,
            workdir=workdir,
            timeout_ms=resolved_timeout_ms,
            stdin=stdin,
            detached=detached,
            stream=stream,
            max_output_buffer_bytes=max_output_buffer_bytes,
        )

    @staticmethod
    def _parse_exec_cmd_and_timeout(
        cmd: tuple[str | Sequence[str], ...],
        *,
        timeout: float | None,
        timeout_ms: int | None,
    ) -> tuple[list[str], int | None]:
        if len(cmd) == 1 and isinstance(cmd[0], (list, tuple)):
            argv: list[str] = []
            for part in cmd[0]:
                if not isinstance(part, str):
                    raise TypeError(f"exec command element must be str, got {type(part).__name__}")
                argv.append(part)
        else:
            argv = []
            for part in cmd:
                if not isinstance(part, str):
                    raise TypeError(
                        "exec expects either `sb.exec('cmd', 'arg', ...)` or a single `sb.exec(['cmd', 'arg'])`"
                    )
                argv.append(part)

        if timeout is not None and timeout_ms is not None:
            raise ValueError("pass either `timeout` or `timeout_ms`, not both")

        resolved_timeout_ms: int | None = timeout_ms
        if timeout is not None:
            max_timeout_s = MAX_EXEC_TIMEOUT_MS / 1000.0
            if isinstance(timeout, bool) or not isinstance(timeout, (int, float)):
                raise ValueError(
                    f"exec timeout must be a finite int or float between 0 and {max_timeout_s:g} s, got {timeout!r}"
                )
            if isinstance(timeout, int):
                if timeout <= 0 or timeout > MAX_EXEC_TIMEOUT_MS // 1000:
                    raise ValueError(
                        f"exec timeout must be > 0 and <= {max_timeout_s:g} s, got {timeout!r}"
                    )
                resolved_timeout_ms = timeout * 1000
            else:
                if not math.isfinite(timeout) or timeout <= 0.0 or timeout > max_timeout_s:
                    raise ValueError(
                        f"exec timeout must be finite, > 0, and <= {max_timeout_s:g} s, got {timeout!r}"
                    )
                resolved_timeout_ms = max(1, round(timeout * 1000.0))

        return argv, resolved_timeout_ms

    @overload
    def exec(
        self,
        *cmd: str | Sequence[str],
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout: float | None = None,
        timeout_ms: int | None = None,
        snapshot: bool = False,
        background: Literal[False] = False,
        stream: Literal[False] = False,
        stdin: str | None = None,
        max_output_buffer_bytes: int | None = None,
        auto_resume: bool | None = None,
    ) -> ExecResult: ...

    @overload
    def exec(
        self,
        *cmd: str | Sequence[str],
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout: float | None = None,
        timeout_ms: int | None = None,
        snapshot: bool = False,
        background: bool = False,
        stream: bool = False,
        stdin: str | None = None,
        max_output_buffer_bytes: int | None = None,
        auto_resume: bool | None = None,
    ) -> ExecResult | ExecHandle: ...

    def exec(
        self,
        *cmd: str | Sequence[str],
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout: float | None = None,
        timeout_ms: int | None = None,
        snapshot: bool = False,
        background: bool = False,
        stream: bool = False,
        stdin: str | None = None,
        max_output_buffer_bytes: int | None = None,
        auto_resume: bool | None = None,
    ) -> ExecResult | ExecHandle:
        """Execute a command inside this sandbox (M2+, never retried except single-shot auto-resume).

        Accepts either `sb.exec("echo", "hello")` or `sb.exec(["echo", "hello"])`.
        When `background=True` or `stream=True`, starts a managed exec session and returns
        an `ExecHandle`; otherwise runs synchronously and returns `ExecResult`.
        """
        argv, resolved_timeout_ms = self._parse_exec_cmd_and_timeout(
            cmd, timeout=timeout, timeout_ms=timeout_ms
        )
        if (background or stream) and snapshot:
            raise ValueError("snapshot=True cannot be combined with background=True or stream=True")

        def _invoke() -> ExecResult | ExecHandle:
            if background or stream:
                return self._client.exec_start(
                    self._info.job_id,
                    argv,
                    env=env,
                    workdir=workdir,
                    timeout_ms=resolved_timeout_ms,
                    stdin=stdin,
                    detached=background,
                    stream=stream,
                    max_output_buffer_bytes=max_output_buffer_bytes,
                )
            return self._client.exec_sandbox(
                self._info.job_id,
                argv,
                env=env,
                workdir=workdir,
                timeout_ms=resolved_timeout_ms,
                snapshot=snapshot,
            )

        should_resume = self._effective_auto_resume(auto_resume)
        resumed = False
        if should_resume and self._info.state.lower() in ("stopped", "paused"):
            self.resume(wait=True)
            resumed = True

        try:
            return _invoke()
        except ApiError as exc:
            if (
                should_resume
                and not resumed
                and exc.status == 409
                and exc.code
                in (
                    "sandbox_stopped",
                    "sandbox_paused",
                    "invalid_state",
                    "not_running",
                    "sandbox_not_ready",
                )
            ):
                self.resume(wait=True)
                return _invoke()
            raise

    def attach(
        self,
        *,
        offset: int = 0,
        kill_on_close: bool = False,
        heartbeat_timeout: float | None = None,
    ) -> ConsoleSession:
        """Attach to this sandbox's console (`rvisor-console/1`); see `ConsoleSession`."""
        return self._client.attach_console(
            self._info.job_id,
            offset=offset,
            kill_on_close=kill_on_close,
            heartbeat_timeout=heartbeat_timeout,
        )

    def issue_attach_ticket(
        self,
        *,
        kind: str | AttachTicketKind = AttachTicketKind.PTY,
        offset: int = 0,
        kill_on_close: bool = False,
    ) -> AttachTicket:
        """Mint a direct interactive attach ticket for this sandbox (`POST /attach-ticket`)."""
        return self._client.issue_attach_ticket(
            self._info.job_id,
            kind=kind,
            offset=offset,
            kill_on_close=kill_on_close,
        )

    def interact(
        self,
        *,
        kill_on_close: bool = False,
        raw: bool | None = None,
        stdin_fd: int = 0,
        stdout_fd: int = 1,
        heartbeat_timeout: float | None = 10.0,
    ) -> int:
        """Attach the local terminal to this sandbox's console until its main process exits,
        and return the status to exit with (see `rvisor.console.interact`).

        `with rvisor.Sandbox(image=..., wait=True) as sb: sys.exit(sb.interact(kill_on_close=True))`
        is `rvisor shell`: the sandbox is terminated on the way out.
        """
        with self.attach(kill_on_close=kill_on_close, heartbeat_timeout=heartbeat_timeout) as session:
            return console_interact(session, raw=raw, stdin_fd=stdin_fd, stdout_fd=stdout_fd)

    def logs(
        self,
        *,
        follow: bool = False,
        offset: int = 0,
        poll_interval: float = 0.05,
    ) -> SandboxOutput | Iterator[bytes]:
        """Read or stream console output written by this sandbox from byte `offset`.

        With `follow=False` (default), returns a `SandboxOutput` snapshot.
        With `follow=True`, yields `bytes` chunks until the sandbox exits.
        """
        if not follow:
            return self._client.sandbox_logs(self._info.job_id, offset=offset)

        def _stream() -> Iterator[bytes]:
            cursor = offset
            while True:
                out = self._client.sandbox_logs(self._info.job_id, offset=cursor)
                if out.data:
                    yield out.data
                    cursor = out.next_offset
                if self.status().is_terminal:
                    tail = self._client.sandbox_logs(self._info.job_id, offset=cursor)
                    if tail.data:
                        yield tail.data
                    break
                time.sleep(poll_interval)

        return _stream()

    def pause(self) -> Snapshot:
        """Durably stop this sandbox and return the snapshot from which it can resume."""
        snap = self.snapshot(mode="stop")
        self._info = replace(self._info, state="stopped", last_snapshot=snap.snapshot_id)
        return snap

    def snapshot(self, *, mode: SnapshotModeLiteral | SnapshotMode = "stop") -> Snapshot:
        """Capture a snapshot of this sandbox (`'stop'`, `'live'`, `'fork'`, `'template'`)."""
        return self._client.snapshot_sandbox(self._info.job_id, mode=mode)

    def fork(
        self,
        *,
        idempotency_key: str | None = None,
        tier: TierLiteral | JobTier | None = None,
        preemption_outcome: PreemptionLiteral | PreemptionOutcome | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        wait: bool = True,
        wait_timeout_ms: int | None = None,
    ) -> Sandbox:
        """Fork this sandbox into a new independent `Sandbox` (ready by default: `wait=True`)."""
        info = self._client.fork_sandbox(
            self._info.job_id,
            idempotency_key=idempotency_key,
            tier=tier,
            preemption_outcome=preemption_outcome,
            vcpus=vcpus,
            vcpus_limit=vcpus_limit,
            ram_mib=ram_mib,
            ram_mib_limit=ram_mib_limit,
            wait=wait,
            wait_timeout_ms=wait_timeout_ms,
        )
        return Sandbox(app=self._app, client=self._client, _info=info, _track=True)

    def terminate(
        self,
        *,
        grace: float | None = None,
        grace_ms: int | None = None,
    ) -> TerminateResponse:
        """Request graceful termination (`SIGTERM`, then `SIGKILL` after grace period in seconds)."""
        resp = self._client.terminate_sandbox(self._info.job_id, grace=grace, grace_ms=grace_ms)
        self._terminated_locally = True
        return resp

    def wait(
        self,
        *,
        timeout: float | None = 30.0,
        poll_interval: float = 0.05,
        wait_through_blackout: bool = False,
    ) -> SandboxInfo:
        """Wait for the sandbox to reach a terminal state (or `region_blackout`
        unless `wait_through_blackout=True`) and return the latest `SandboxInfo`."""
        self._info = self._client.wait_for_exit(
            self._info.job_id,
            timeout=timeout,
            poll_interval=poll_interval,
            wait_through_blackout=wait_through_blackout,
        )
        return self._info

    def __enter__(self) -> Sandbox:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._info.is_missing or self.state.lower() == "stopped":
            return
        try:
            self.terminate()
        except NotFoundError:
            pass
        except RvisorError:
            # Never mask an active exception raised inside the `with` block,
            # and do not fail cleanup when the sandbox is in region_blackout.
            if exc_type is None and not self._info.is_region_blackout:
                raise

    def __repr__(self) -> str:
        return f"Sandbox(id={self.id!r}, state={self.state!r})"


class App:
    """Modal-inspired application container grouping sandboxes and entrypoints.

    Supports both:
    - Context manager: `with app.run(): sb = rvisor.Sandbox()`
    - Decorator: `@rvisor.App("my-job")` or `@app.function()`

    Each `with app.run():` block gets its own isolated `ContextVar` frame, so
    concurrent threads and nested/repeated runs never cross-talk or leak handles.
    """

    def __init__(
        self,
        name: str = "default",
        *,
        url: str | None = None,
        api_key: str | None = None,
        data_url: str | None = None,
        cleanup_on_exit: bool = True,
    ) -> None:
        self.name = name
        self._url = url
        self._api_key = api_key
        self._data_url = data_url
        self._cleanup_on_exit = cleanup_on_exit
        self._functions: dict[str, FunctionHandle] = {}
        self._workflows: dict[str, WorkflowHandle] = {}
        self._steps: dict[str, StepHandle] = {}
        self._services: dict[str, ServiceHandle] = {}
        self._classes: dict[str, type[Any]] = {}

    @property
    def sandboxes(self) -> list[Sandbox]:
        """Sandboxes created/forked/resumed within the current active `app.run()` frame."""
        frame = _ACTIVE_FRAME.get()
        if frame is not None and frame.app is self:
            return frame.snapshot_tracked()
        return []

    def sandbox(self, **kwargs: Any) -> Sandbox:
        """Create a sandbox scoped to this `App`.

        Accepts the same keyword arguments as `Sandbox.create`, including `runtime`
        (`'warden'`, `'bare'`, or `'vivid'`; `'vivid'` runs a VM runtime with no
        network in this slice and is refused by APIs until Vivid admission lands).
        """
        kwargs.setdefault("app", self)
        return Sandbox(**kwargs)

    def ring(self, name: str | None = None, **kwargs: Any) -> Ring:
        """Create or open a `Ring` scoped to this `App`'s namespace / ephemeral session."""
        kwargs.setdefault("app", self)
        return Ring(name, **kwargs)

    def queue(self, name: str | None = None, **kwargs: Any) -> Queue:
        """Create or open a `Queue` scoped to this `App`'s namespace / ephemeral session."""
        kwargs.setdefault("app", self)
        return Queue(name, **kwargs)

    def dict(self, name: str | None = None, **kwargs: Any) -> Dict:
        """Create or open a `Dict` scoped to this `App`'s namespace / ephemeral session."""
        kwargs.setdefault("app", self)
        return Dict(name, **kwargs)

    def counter(self, name: str | None = None, **kwargs: Any) -> Counter:
        """Create or open a `Counter` scoped to this `App`'s namespace / ephemeral session."""
        kwargs.setdefault("app", self)
        return Counter(name, **kwargs)

    def lock(self, name: str | None = None, **kwargs: Any) -> Lock:
        """Create or open a `Lock` scoped to this `App`'s namespace / ephemeral session."""
        kwargs.setdefault("app", self)
        return Lock(name, **kwargs)

    def rlock(self, name: str | None = None, **kwargs: Any) -> RLock:
        """Create or open an `RLock` scoped to this `App`'s namespace / ephemeral session."""
        kwargs.setdefault("app", self)
        return RLock(name, **kwargs)

    def rwlock(self, name: str | None = None, **kwargs: Any) -> RWLock:
        """Create or open an `RWLock` scoped to this `App`'s namespace / ephemeral session."""
        kwargs.setdefault("app", self)
        return RWLock(name, **kwargs)

    def future(
        self,
        name: str | None = None,
        **kwargs: Any,
    ) -> Future:
        """Create a `Future` scoped to this `App`'s namespace / ephemeral session."""
        kwargs.setdefault("app", self)
        return Future(name, **kwargs)

    @contextmanager
    def run(
        self,
        *,
        client: Client | None = None,
        data_client: DataClient | None = None,
    ) -> Iterator[App]:
        """Run a block with this `App` active, cleaning up sandboxes and ephemeral data on exit."""
        frame = _AppRunFrame(
            app=self,
            _client=client,
            _owns_client=False,
            _data_client=data_client,
            _owns_data_client=False,
        )
        token = _ACTIVE_FRAME.set(frame)
        try:
            yield self
        finally:
            _ACTIVE_FRAME.reset(token)
            frame.run_cleanups()
            if self._cleanup_on_exit:
                for sb in reversed(frame.snapshot_tracked()):
                    if sb._terminated_locally or sb.info.is_terminal:
                        continue
                    try:
                        sb.terminate()
                    except RvisorError:
                        pass
                frame.close_data_sessions()
            else:
                frame.stop_data_session_heartbeats()
            frame.close_owned_clients()

    def function(
        self,
        fn: Callable[..., _T] | None = None,
        *,
        name: str | None = None,
        tier: TierLiteral | JobTier = "spot",
        within: float | None = None,
        runtime: RuntimeLiteral | JobRuntime = "warden",
        image: Any = None,
        schedule: Cron | None = None,
        serialize: str = "pickle",
        vcpus: float = 1.0,
        ram_mib: int = 512,
        auto_worker: bool = True,
        worker_concurrency: int = 4,
    ) -> Any:
        """Register a named deployed `Function` on this `App` (defaults to `tier='spot'`)."""

        def decorator(func: Callable[..., _T]) -> FunctionHandle:
            handle = FunctionHandle(
                func,
                name=name,
                app=self,
                tier=tier,
                within=within,
                runtime=runtime,
                image=image,
                schedule=schedule,
                serialize=serialize,
                vcpus=vcpus,
                ram_mib=ram_mib,
                auto_worker=auto_worker,
                worker_concurrency=worker_concurrency,
            )
            self._functions[handle.name] = handle
            return handle

        if fn is not None:
            return decorator(fn)
        return decorator

    def cron(
        self,
        expr: str | Cron,
        *,
        name: str | None = None,
        tier: TierLiteral | JobTier = "spot",
        within: float | None = None,
        runtime: RuntimeLiteral | JobRuntime = "warden",
        image: Any = None,
        at_least_once: bool = True,
        cancel_existing_run: bool = False,
        serialize: str = "pickle",
        vcpus: float = 1.0,
        ram_mib: int = 512,
    ) -> Callable[[Callable[..., _T]], FunctionHandle]:
        """Register a cron-scheduled function on this `App` (`@app.cron('*/5 * * * *')`)."""
        cron_obj = (
            expr
            if isinstance(expr, Cron)
            else Cron(
                expr,
                at_least_once=at_least_once,
                cancel_existing_run=cancel_existing_run,
            )
        )
        return self.function(
            name=name,
            tier=tier,
            within=within,
            runtime=runtime,
            image=image,
            schedule=cron_obj,
            serialize=serialize,
            vcpus=vcpus,
            ram_mib=ram_mib,
        )

    def cls(
        self,
        target_cls: type[_T] | None = None,
        *,
        name: str | None = None,
        tier: TierLiteral | JobTier = "spot",
        runtime: RuntimeLiteral | JobRuntime = "warden",
        image: Any = None,
        vcpus: float = 1.0,
        ram_mib: int = 512,
    ) -> Any:
        """Register a stateful class on this `App` (`@app.cls(image=...)`)."""
        resolved_tier = JobTier.coerce(tier)
        resolved_rt = JobRuntime.coerce(runtime)

        def decorator(klass: type[_T]) -> type[_T]:
            cls_name = name or klass.__name__
            setattr(
                klass,
                "_rvisor_cls_spec",
                {
                    "name": cls_name,
                    "app_name": self.name,
                    "tier": resolved_tier.value,
                    "runtime": resolved_rt.value,
                    "image": image,
                    "vcpus": float(vcpus),
                    "ram_mib": int(ram_mib),
                },
            )
            self._classes[cls_name] = klass
            return klass

        if target_cls is not None:
            return decorator(target_cls)
        return decorator

    def workflow(
        self,
        fn: Callable[..., _T] | None = None,
        *,
        name: str | None = None,
        tier: TierLiteral | JobTier = "spot",
        within: float | None = None,
        runtime: RuntimeLiteral | JobRuntime = "warden",
        schedule: Cron | None = None,
        serialize: str = "pickle",
    ) -> Any:
        """Register a named deployed `Workflow` on this `App` (defaults to `tier='spot'`)."""

        def decorator(func: Callable[..., _T]) -> WorkflowHandle:
            handle = WorkflowHandle(
                func,
                name=name,
                app=self,
                tier=tier,
                within=within,
                runtime=runtime,
                schedule=schedule,
                serialize=serialize,
            )
            self._workflows[handle.name] = handle
            return handle

        if fn is not None:
            return decorator(fn)
        return decorator

    def step(
        self,
        fn: Callable[..., _T] | None = None,
        *,
        name: str | None = None,
        tier: TierLiteral | JobTier = "spot",
        within: float | None = None,
        runtime: RuntimeLiteral | JobRuntime = "warden",
        retry_policy: RetryPolicy | None = None,
        serialize: str = "pickle",
    ) -> Any:
        """Register a durable `Step` scoped to this `App` (defaults to `tier='spot'`)."""

        def decorator(func: Callable[..., _T]) -> StepHandle:
            handle = StepHandle(
                func,
                name=name,
                app=self,
                tier=tier,
                within=within,
                runtime=runtime,
                retry_policy=retry_policy,
                serialize=serialize,
            )
            self._steps[handle.name] = handle
            return handle

        if fn is not None:
            return decorator(fn)
        return decorator

    def server(
        self,
        fn: Callable[..., _T] | None = None,
        *,
        port: int = 8080,
        name: str | None = None,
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
        runtime: RuntimeLiteral | JobRuntime = "warden",
        image: Any = None,
        vcpus: float = 1.0,
        ram_mib: int = 512,
    ) -> Any:
        """Thin SDK spelling for a deployed long-lived service replica pool."""

        def decorator(func: Callable[..., _T]) -> ServiceHandle:
            handle = Server(
                func,
                port=port,
                name=name,
                app=self,
                balancing=balancing,
                hash_key_source=hash_key_source,
                load_factor_pct=load_factor_pct,
                exposure=exposure,
                per_request_router=per_request_router,
                drain_timeout=drain_timeout,
                scale_from_zero=scale_from_zero,
                auth=auth,
                min_replicas=min_replicas,
                max_replicas=max_replicas,
                target_in_flight=target_in_flight,
                tier=tier,
                runtime=runtime,
                image=image,
                vcpus=vcpus,
                ram_mib=ram_mib,
            )
            self._services[handle.spec.name] = handle
            return handle

        if fn is not None:
            return decorator(fn)
        return decorator

    def deploy(
        self,
        *,
        image: Image | str | None = None,
        python: str = "python3",
        env: Mapping[str, str] | None = None,
        tenant_id: int | None = None,
        client: Client | None = None,
        data_client: DataClient | None = None,
        **pool: Any,
    ) -> dict[str, Any]:
        """Deploy all registered `@app.function` and `@app.workflow` entries on this `App`."""
        from .deploy import deploy_function
        from .workflow_deploy import deploy_workflow

        resolved_client = _get_default_client(client=client, app=self)
        resolved_data = get_default_data_client(data_client=data_client, app=self)
        default_img = (
            (image.name or image.oci) if isinstance(image, Image) else image
        )

        deployed_fns: dict[str, Any] = {}
        for fn_name, handle in self._functions.items():
            fn_img = handle.image
            if isinstance(fn_img, Image):
                fn_img = fn_img.name or fn_img.oci
            eff_img = fn_img or default_img
            if not eff_img:
                raise ValueError(
                    f"App.deploy requires an `image` for function {fn_name!r}"
                )
            deployed_fns[fn_name] = deploy_function(
                handle,
                image=str(eff_img),
                name=fn_name,
                python=python,
                env=env,
                tenant_id=tenant_id,
                client=resolved_client,
                data_client=resolved_data,
                tier=handle.tier,
                **pool,
            )

        deployed_wfs: dict[str, Any] = {}
        for wf_name, handle in self._workflows.items():
            if not default_img:
                raise ValueError(
                    f"App.deploy requires an `image` for workflow {wf_name!r}"
                )
            step_map = {k: h._fn for k, h in self._steps.items()}
            deployed_wfs[wf_name] = deploy_workflow(
                handle,
                steps=step_map,
                image=str(default_img),
                name=wf_name,
                python=python,
                env=env,
                tenant_id=tenant_id,
                client=resolved_client,
                data_client=resolved_data,
                tier=handle.tier,
                **pool,
            )

        return {"functions": deployed_fns, "workflows": deployed_wfs}

    def __call__(self, fn: Callable[..., _T]) -> FunctionHandle:
        """Allow `@rvisor.App("name")` to be used directly as a function decorator."""
        return self.function(fn)

