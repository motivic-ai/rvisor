"""Modal-inspired high-level Python SDK surface (`from rvisor import rvisor`)."""

from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field, replace
from functools import partial, wraps
import math
import shlex
import threading
from typing import Any, Callable, Concatenate, Generic, Iterator, Mapping, ParamSpec, Protocol, Sequence, TypeVar, overload

from .client import Client, generate_request_id, resolve_api_key, resolve_api_url
from .console import ConsoleSession, SandboxOutput
from .console import interact as console_interact
from .rpc import is_rpc_url, resolve_rpc_url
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
    validate_schedule,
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
from .data_client import (
    Consistency,
    DataClient,
    DataSession,
    LockMode,
    ObjectKind,
    StatusCode,
    resolve_data_url,
)
from .errors import (
    ApiError,
    BoundViolationError,
    CasMismatchError,
    ConfigurationError,
    DataError,
    DataTimeoutError,
    DrainingError,
    ExecBusyError,
    ExecFailedError,
    ExecLimitError,
    ExecTimeoutError,
    FutureError,
    FutureResolvedError,
    LockContendedError,
    LockError,
    LockExpiredError,
    LockNotHeldError,
    LockTakenError,
    NotFoundError,
    NotLeaderError,
    RevisionConflictError,
    RingLaggedError,
    RvisorError,
    SandboxNotRunningError,
    TimeoutError,
    TransportError,
    TunnelConflictError,
    TunnelGenerationConflictError,
    TunnelGoneError,
    TunnelLimitError,
    TunnelNotTokenAuthError,
    TxConflictError,
    UnsupportedOperationError,
)
from .types import (
    AcmeChallenge,
    AliasBinding,
    AliasListResponse,
    ApiKeyMetadata,
    AttachTicket,
    AttachTicketKind,
    CertificateList,
    CertificateMetadata,
    CreateMode,
    CustomDomainRecord,
    DeleteAliasResponse,
    DeleteFunctionPoolResponse,
    DeleteIngressRouteResponse,
    DeleteTunnelResponse,
    ExecResult,
    ExitReason,
    FrontendQuotasResponse,
    FrontendSandboxItem,
    FrontendSandboxResponse,
    FrontendSandboxesResponse,
    FrontendSandboxesSummary,
    FrontendWorkersResponse,
    FrontendWorkersSummary,
    FunctionPool,
    FunctionPoolList,
    FunctionQueueSample,
    FunctionRevision,
    FunctionRevisionStatus,
    FunctionStatus,
    GpuConstraint,
    GuestArch,
    GuestOs,
    HealthStatus,
    IngressLookupResponse,
    IngressRouteRecord,
    IssuedApiKey,
    IssuedServiceToken,
    JobRuntime,
    JobTier,
    MAX_EXEC_TIMEOUT_MS,
    PreemptionOutcome,
    RetireFunctionRevisionResponse,
    RevokedServiceToken,
    SandboxExit,
    SandboxInfo,
    ScaleFunctionResponse,
    SchedulingConstraints,
    ServiceAuthMode,
    ServiceTokenList,
    ServiceTokenMetadata,
    ShardQuotaUsage,
    Snapshot,
    SnapshotMode,
    StoreCertificateRequest,
    TenantQuotaSnapshot,
    TenantRecord,
    TerminateOutcome,
    TerminateResponse,
    TierQuotaConfig,
    TierQuotaUsage,
    TunnelAuth,
    TunnelCurrent,
    TunnelGenerationCurrent,
    TunnelInfo,
    TunnelList,
    WorkerInfo,
    validate_digest,
    validate_job_id,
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
    """Image, cold-boot spec, snapshot, or multi-step build recipe descriptor."""

    name: str | None = None
    image_digest: str | None = None
    spec_digest: str | None = None
    manifest_digest: str | None = None
    build_recipe: ImageBuildRecipe | None = None

    @classmethod
    def ubuntu_slim(cls, tag: str = "latest") -> Image:
        """Default lightweight Ubuntu image reference."""
        ref = f"ubuntu-slim:{tag}"
        return cls(name=ref, build_recipe=ImageBuildRecipe(base_image=ref))

    @classmethod
    def debian_slim(cls, python_version: str = "3.12") -> Image:
        """Lightweight Debian+Python base image reference (Modal-style)."""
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
            else (self.name or "ubuntu-slim:latest")
        )
        prior = self.build_recipe.steps if self.build_recipe is not None else ()
        no_cache = self.build_recipe.no_cache if self.build_recipe is not None else False
        return Image(
            name=self.name or base,
            image_digest=self.image_digest,
            spec_digest=self.spec_digest,
            manifest_digest=self.manifest_digest,
            build_recipe=ImageBuildRecipe(
                base_image=base,
                steps=prior + tuple(extra_steps),
                final_snapshot_mode="full",
                no_cache=no_cache,
            ),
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
    def from_digest(
        cls,
        manifest_digest: str,
        *,
        name: str | None = None,
    ) -> Image:
        """Reference an image or template by 64-hex BLAKE3 manifest digest."""
        return cls(
            name=name,
            manifest_digest=validate_digest(manifest_digest, "manifest_digest"),
        )

    @classmethod
    def cold_boot(
        cls,
        *,
        spec_digest: str,
        image_digest: str | None = None,
        name: str | None = None,
    ) -> Image:
        """Construct a cold-boot descriptor referencing a Spec blob (and optional image digest)."""
        return cls(
            name=name,
            spec_digest=validate_digest(spec_digest, "spec_digest"),
            image_digest=(
                validate_digest(image_digest, "image_digest")
                if image_digest is not None
                else None
            ),
        )

    @classmethod
    def from_snapshot(cls, snapshot: Snapshot | str) -> Image:
        """Start a new sandbox from an existing `Snapshot` or manifest digest."""
        if isinstance(snapshot, Snapshot):
            return cls(
                name=f"snapshot:{snapshot.snapshot_id}",
                manifest_digest=validate_digest(snapshot.manifest_digest, "manifest_digest"),
            )
        return cls.from_digest(snapshot)


def _resolve_image_args(
    image: Image | Snapshot | str | None,
    *,
    manifest_digest: str | None,
    spec_digest: str | None,
    image_digest: str | None,
) -> tuple[str | None, str | None, str | None, str | None]:
    img_name: str | None = None
    m_dig = manifest_digest
    s_dig = spec_digest
    i_dig = image_digest

    if isinstance(image, Snapshot):
        img_name = f"snapshot:{image.snapshot_id}"
        m_dig = m_dig or image.manifest_digest
    elif isinstance(image, Image):
        img_name = image.name
        m_dig = m_dig or image.manifest_digest
        s_dig = s_dig or image.spec_digest
        i_dig = i_dig or image.image_digest
    elif isinstance(image, str):
        img_name = image

    return img_name, m_dig, s_dig, i_dig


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
            removed = resp.removed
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
                info.tunnel_id,
                info.generation,
            )
        except NotFoundError as exc:
            raise TunnelGoneError(
                self._job_id,
                info.port,
                info.tunnel_id,
            ) from exc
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
        runtime: str | JobRuntime | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        within_ms: int | None = None,
        preemption_outcome: str | PreemptionOutcome | None = None,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        shape_class: int | None = None,
        deadline_unix_ms: int | None = None,
        request_id: str | None = None,
        manifest_digest: str | None = None,
        spec_digest: str | None = None,
        image_digest: str | None = None,
        argv: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        tty: bool | None = None,
        wait_ready: bool | None = None,
        constraints: SchedulingConstraints | None = None,
        arch: str | GuestArch | None = None,
        os: str | GuestOs | None = None,
        cpu_caps: Sequence[str] | None = None,
        cpu_perf: float | None = None,
        cpu_class: str | None = None,
        gpu: GpuConstraint | None = None,
        region: str | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        disk_mib: int | None = None,
        sensitive: bool | None = None,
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

        if _info is not None:
            self._info = _info
        else:
            img_name, m_dig, s_dig, i_dig = _resolve_image_args(
                image,
                manifest_digest=manifest_digest,
                spec_digest=spec_digest,
                image_digest=image_digest,
            )
            create_mode = CreateMode.CLONE if isinstance(image, Snapshot) else CreateMode.CREATE
            if isinstance(image, Snapshot):
                img_name = None
            self._info = self._client.create_sandbox(
                request_id=request_id,
                mode=create_mode,
                runtime=runtime,
                manifest_digest=m_dig,
                spec_digest=s_dig,
                image_digest=i_dig,
                image=img_name,
                argv=argv,
                env=env,
                tty=tty,
                tier=tier,
                within_ms=within_ms,
                preemption_outcome=preemption_outcome,
                cpu_millis=cpu_millis,
                memory_mib=memory_mib,
                shape_class=shape_class,
                deadline_unix_ms=deadline_unix_ms,
                wait_ready=wait_ready,
                constraints=constraints,
                arch=arch,
                os=os,
                cpu_caps=cpu_caps,
                cpu_perf=cpu_perf,
                cpu_class=cpu_class,
                gpu=gpu,
                region=region,
                vcpus=vcpus,
                vcpus_limit=vcpus_limit,
                ram_mib=ram_mib,
                ram_mib_limit=ram_mib_limit,
                disk_mib=disk_mib,
                sensitive=sensitive,
            )

        if _track and self._frame is not None:
            self._frame.track(self)

    @classmethod
    def create(
        cls,
        *,
        image: Image | Snapshot | str | None = None,
        runtime: str | JobRuntime | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        within_ms: int | None = None,
        preemption_outcome: str | PreemptionOutcome | None = None,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        shape_class: int | None = None,
        deadline_unix_ms: int | None = None,
        request_id: str | None = None,
        manifest_digest: str | None = None,
        spec_digest: str | None = None,
        image_digest: str | None = None,
        argv: Sequence[str] | None = None,
        env: Mapping[str, str] | None = None,
        tty: bool | None = None,
        wait_ready: bool | None = None,
        constraints: SchedulingConstraints | None = None,
        arch: str | GuestArch | None = None,
        os: str | GuestOs | None = None,
        cpu_caps: Sequence[str] | None = None,
        cpu_perf: float | None = None,
        cpu_class: str | None = None,
        gpu: GpuConstraint | None = None,
        region: str | None = None,
        vcpus: float | None = None,
        vcpus_limit: float | None = None,
        ram_mib: int | None = None,
        ram_mib_limit: int | None = None,
        disk_mib: int | None = None,
        sensitive: bool | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Create and return a new `Sandbox`.

        Args:
            runtime: Isolation runtime (`'rvisor'`, `'bare'`, or `'vivid'`). `'vivid'`
                runs a VM runtime with no network in this slice and is refused by APIs
                until Vivid admission lands.
        """
        return cls(
            image=image,
            runtime=runtime,
            tier=tier,
            within_ms=within_ms,
            preemption_outcome=preemption_outcome,
            cpu_millis=cpu_millis,
            memory_mib=memory_mib,
            shape_class=shape_class,
            deadline_unix_ms=deadline_unix_ms,
            request_id=request_id,
            manifest_digest=manifest_digest,
            spec_digest=spec_digest,
            image_digest=image_digest,
            argv=argv,
            env=env,
            tty=tty,
            wait_ready=wait_ready,
            constraints=constraints,
            arch=arch,
            os=os,
            cpu_caps=cpu_caps,
            cpu_perf=cpu_perf,
            cpu_class=cpu_class,
            gpu=gpu,
            region=region,
            vcpus=vcpus,
            vcpus_limit=vcpus_limit,
            ram_mib=ram_mib,
            ram_mib_limit=ram_mib_limit,
            disk_mib=disk_mib,
            sensitive=sensitive,
            app=app,
            client=client,
        )

    @classmethod
    def from_id(cls, job_id: str, *, client: Client | None = None) -> Sandbox:
        """Attach to an existing sandbox by its job ID (`job-...`).

        Does NOT register the attached sandbox for `App.run()` auto-termination.
        """
        c = _get_default_client(client=client)
        info = c.get_sandbox(validate_job_id(job_id))
        return cls(client=c, _info=info, _track=False)

    @classmethod
    def clone(
        cls,
        snapshot: Snapshot | str,
        *,
        request_id: str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome = PreemptionOutcome.MOVE,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        name: str | None = None,
        wait_ready: bool | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Clone a new sandbox from a `Snapshot` or 64-hex `manifest_digest`."""
        m_dig = (
            validate_digest(snapshot.manifest_digest, "manifest_digest")
            if isinstance(snapshot, Snapshot)
            else validate_digest(snapshot, "manifest_digest")
        )
        c = _get_default_client(client=client, app=app)
        info = c.create_sandbox(
            request_id=request_id,
            mode=CreateMode.CLONE,
            manifest_digest=m_dig,
            tier=tier,
            preemption_outcome=preemption_outcome,
            cpu_millis=cpu_millis,
            memory_mib=memory_mib,
            name=name,
            wait_ready=wait_ready,
        )
        return cls(app=app, client=c, _info=info, _track=True)

    @_SandboxResume
    def resume(
        cls: type[Sandbox],
        handle: Sandbox | None,
        job_id: str,
        *,
        manifest_digest: str | Snapshot | None = None,
        request_id: str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome = PreemptionOutcome.MOVE,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        name: str | None = None,
        wait_ready: bool | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Resume a paused sandbox by ID or resume this handle in place, using its client.

        Only a paused sandbox resumes. One that ended any other way is refused (`ApiError` 409)
        and stays ended; `Sandbox.clone` starts a new sandbox from a snapshot of it.
        """
        m_dig: str | None = None
        if isinstance(manifest_digest, Snapshot):
            m_dig = validate_digest(manifest_digest.manifest_digest, "manifest_digest")
        elif manifest_digest is not None:
            m_dig = validate_digest(manifest_digest, "manifest_digest")
        if handle is not None:
            if client is not None and client is not handle._client:
                raise ValueError("Use Sandbox.resume(job_id, client=...) to resume with another client")
            if app is not None and app is not handle._app:
                raise ValueError("Use Sandbox.resume(job_id, app=...) to resume in another app")
            client = handle._client
        c = _get_default_client(client=client, app=app)
        info = c.resume_sandbox(
            validate_job_id(job_id),
            request_id=request_id,
            manifest_digest=m_dig,
            tier=tier,
            preemption_outcome=preemption_outcome,
            cpu_millis=cpu_millis,
            memory_mib=memory_mib,
            name=name,
            wait_ready=wait_ready,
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
        return self._client.set_alias(alias, self._info.job_id, network_id=network_id)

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
        resp = self._client.delete_tunnel(self._info.job_id, port)
        return resp.removed

    def exec(
        self,
        *cmd: str | Sequence[str],
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout: float | None = None,
        timeout_ms: int | None = None,
        snapshot: bool = False,
    ) -> ExecResult:
        """Execute a command inside this sandbox (M2+, never retried).

        Accepts either `sb.exec("echo", "hello")` or `sb.exec(["echo", "hello"])`.
        Pass `timeout` (seconds as a finite `int` or `float`, `0 < timeout <= 3600`; fractional
        milliseconds are rounded to the nearest millisecond with ties to even and clamped below at
        1 ms) or `timeout_ms` (`int` in `1..=3_600_000`; server default 60 s).
        """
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

        return self._client.exec_sandbox(
            self._info.job_id,
            argv,
            env=env,
            workdir=workdir,
            timeout_ms=resolved_timeout_ms,
            snapshot=snapshot,
        )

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

        `with rvisor.Sandbox(spec_digest=..., wait_ready=True) as sb: sys.exit(sb.interact(kill_on_close=True))`
        is `rvisor shell`: the sandbox is terminated on the way out.
        """
        with self.attach(kill_on_close=kill_on_close, heartbeat_timeout=heartbeat_timeout) as session:
            return console_interact(session, raw=raw, stdin_fd=stdin_fd, stdout_fd=stdout_fd)

    def output(self, *, offset: int = 0) -> SandboxOutput:
        """What this sandbox has written to its console from byte `offset`."""
        return self._client.sandbox_output(self._info.job_id, offset=offset)

    def pause(self) -> Snapshot:
        """Durably stop this sandbox and return the snapshot from which it can resume."""
        snap = self.snapshot(mode=SnapshotMode.STOP)
        self._info = replace(self._info, state="stopped", last_snapshot=snap.manifest_digest)
        return snap

    def snapshot(self, *, mode: str | SnapshotMode = SnapshotMode.STOP) -> Snapshot:
        """Capture a snapshot of this sandbox (M2+/M3+)."""
        return self._client.snapshot_sandbox(self._info.job_id, mode=mode)

    def fork(
        self,
        *,
        request_id: str | None = None,
        tier: str | JobTier | None = None,
        preemption_outcome: str | PreemptionOutcome | None = None,
        wait_ready: bool | None = None,
    ) -> Sandbox:
        """Fork this sandbox into a new independent `Sandbox` (M3+)."""
        info = self._client.fork_sandbox(
            self._info.job_id,
            request_id=request_id,
            tier=tier,
            preemption_outcome=preemption_outcome,
            wait_ready=wait_ready,
        )
        return Sandbox(app=self._app, client=self._client, _info=info, _track=True)

    def terminate(self, *, grace_ms: int | None = None) -> TerminateResponse:
        """Request graceful termination (`SIGTERM`, then `SIGKILL` after grace period)."""
        resp = self._client.terminate_sandbox(self._info.job_id, grace_ms=grace_ms)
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
        (`'rvisor'`, `'bare'`, or `'vivid'`; `'vivid'` runs a VM runtime with no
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
    ) -> tuple[FutureHandle, FutureControl]:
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
        schedule: str | JobTier = JobTier.SPOT,
        within: float | None = None,
        runtime: str | JobRuntime = JobRuntime.RVISOR,
        image: Any = None,
        trigger: Cron | None = None,
        serialize: str = "pickle",
        cpu_millis: int = 1000,
        memory_mib: int = 512,
        auto_worker: bool = True,
        worker_concurrency: int = 4,
    ) -> Any:
        """Register a named deployed `Function` on this `App` (defaults to `schedule='spot'`)."""

        def decorator(func: Callable[..., _T]) -> FunctionHandle:
            handle = FunctionHandle(
                func,
                name=name,
                app=self,
                schedule=schedule,
                within=within,
                runtime=runtime,
                image=image,
                trigger=trigger,
                serialize=serialize,
                cpu_millis=cpu_millis,
                memory_mib=memory_mib,
                auto_worker=auto_worker,
                worker_concurrency=worker_concurrency,
            )
            self._functions[handle.name] = handle
            return handle

        if fn is not None:
            return decorator(fn)
        return decorator

    def workflow(
        self,
        fn: Callable[..., _T] | None = None,
        *,
        name: str | None = None,
        schedule: str | JobTier = JobTier.SPOT,
        within: float | None = None,
        runtime: str | JobRuntime = JobRuntime.RVISOR,
        trigger: Cron | None = None,
        serialize: str = "pickle",
    ) -> Any:
        """Register a named deployed `Workflow` on this `App` (defaults to `schedule='spot'`)."""

        def decorator(func: Callable[..., _T]) -> WorkflowHandle:
            handle = WorkflowHandle(
                func,
                name=name,
                app=self,
                schedule=schedule,
                within=within,
                runtime=runtime,
                trigger=trigger,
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
        schedule: str | JobTier = JobTier.SPOT,
        within: float | None = None,
        runtime: str | JobRuntime = JobRuntime.RVISOR,
        retry_policy: RetryPolicy | None = None,
        serialize: str = "pickle",
    ) -> Any:
        """Register a durable `Step` scoped to this `App` (defaults to `schedule='spot'`)."""

        def decorator(func: Callable[..., _T]) -> StepHandle:
            handle = StepHandle(
                func,
                name=name,
                app=self,
                schedule=schedule,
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
        drain_timeout_ms: int = 30_000,
        scale_from_zero: ScaleFromZeroConfig | None = None,
        auth: str | AuthMode = AuthMode.PUBLIC,
        min_replicas: int = 0,
        max_replicas: int = 16,
        target_in_flight: int = 32,
        schedule: str | JobTier = JobTier.ON_DEMAND,
        runtime: str | JobRuntime = JobRuntime.RVISOR,
        image: Any = None,
        cpu_millis: int = 1000,
        memory_mib: int = 512,
    ) -> Any:
        """Thin SDK spelling for a deployed long-lived service replica pool (Issue #210 / #212)."""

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
                drain_timeout_ms=drain_timeout_ms,
                scale_from_zero=scale_from_zero,
                auth=auth,
                min_replicas=min_replicas,
                max_replicas=max_replicas,
                target_in_flight=target_in_flight,
                schedule=schedule,
                runtime=runtime,
                image=image,
                cpu_millis=cpu_millis,
                memory_mib=memory_mib,
            )
            self._services[handle.spec.name] = handle
            return handle

        if fn is not None:
            return decorator(fn)
        return decorator

    def __call__(self, fn: Callable[..., _T]) -> FunctionHandle:
        """Allow `@rvisor.App("name")` to be used directly as a function decorator."""
        return self.function(fn)


class _FrontendNamespace:
    """Read-only `/v1/frontend/*` JSON display namespace (`rvisor.frontend.*`)."""

    @staticmethod
    def sandboxes(*, client: Client | None = None) -> FrontendSandboxesResponse:
        """Read-only JSON display summary of sandboxes (`GET /v1/frontend/sandboxes`)."""
        return _get_default_client(client=client).frontend_sandboxes()

    @staticmethod
    def sandbox(job_id: str, *, client: Client | None = None) -> FrontendSandboxResponse:
        """Read-only JSON display view of one sandbox (`GET /v1/frontend/sandboxes/<id>`)."""
        return _get_default_client(client=client).frontend_sandbox(job_id)

    @staticmethod
    def workers(*, client: Client | None = None) -> FrontendWorkersResponse:
        """Read-only JSON display summary of workers (`GET /v1/frontend/workers`)."""
        return _get_default_client(client=client).frontend_workers()

    @staticmethod
    def quotas(
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> FrontendQuotasResponse:
        """Read-only JSON display of tenant quotas (`GET /v1/frontend/quotas`)."""
        return _get_default_client(client=client).frontend_quotas(tenant_id=tenant_id)


class _AliasesNamespace:
    """Tenant-scoped sandbox alias directory (`rvisor.aliases.*`)."""

    @staticmethod
    def list(*, client: Client | None = None) -> AliasListResponse:
        return _get_default_client(client=client).list_aliases()

    @staticmethod
    def get(alias: str, *, client: Client | None = None) -> AliasBinding:
        return _get_default_client(client=client).get_alias(alias)

    @staticmethod
    def set(
        alias: str,
        job_id: str,
        *,
        network_id: int | None = None,
        client: Client | None = None,
    ) -> AliasBinding:
        return _get_default_client(client=client).set_alias(alias, job_id, network_id=network_id)

    @staticmethod
    def delete(alias: str, *, client: Client | None = None) -> DeleteAliasResponse:
        return _get_default_client(client=client).delete_alias(alias)


class _TenantsNamespace:
    """Tenant, API key, and quota management (`rvisor.tenants.*`)."""

    @staticmethod
    def create(
        tenant_id: int,
        *,
        name: str | None = None,
        quota_mode: str | None = None,
        enabled: bool | None = None,
        issue_key: bool = False,
        api_key: str | None = None,
        client: Client | None = None,
    ) -> TenantRecord:
        return _get_default_client(client=client).create_tenant(
            tenant_id,
            name=name,
            quota_mode=quota_mode,
            enabled=enabled,
            issue_key=issue_key,
            api_key=api_key,
        )

    @staticmethod
    def list(*, client: Client | None = None) -> list[TenantRecord]:
        return _get_default_client(client=client).list_tenants()

    @staticmethod
    def get(tenant_id: int, *, client: Client | None = None) -> TenantRecord:
        return _get_default_client(client=client).get_tenant(tenant_id)

    @staticmethod
    def issue_key(
        tenant_id: int,
        *,
        label: str | None = None,
        api_key: str | None = None,
        client: Client | None = None,
    ) -> IssuedApiKey:
        return _get_default_client(client=client).issue_tenant_key(
            tenant_id, label=label, api_key=api_key
        )

    @staticmethod
    def keys(tenant_id: int, *, client: Client | None = None) -> list[ApiKeyMetadata]:
        return _get_default_client(client=client).list_tenant_keys(tenant_id)

    @staticmethod
    def quotas(tenant_id: int, *, client: Client | None = None) -> TenantQuotaSnapshot:
        return _get_default_client(client=client).get_tenant_quotas(tenant_id)


class _IngressNamespace:
    """Shared-address ingress route & custom-domain directory (`rvisor.ingress.*`)."""

    @staticmethod
    def upsert_route(
        hostname: str,
        *,
        job_id: str,
        port: int = 8080,
        network_id: int | None = None,
        exposure_mode: str = "shared_proxy",
        tls_mode: str = "terminate",
        auth_mode: str | ServiceAuthMode | None = None,
        cert_id: int | None = None,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> IngressRouteRecord:
        return _get_default_client(client=client).upsert_ingress_route(
            hostname,
            job_id=job_id,
            port=port,
            network_id=network_id,
            exposure_mode=exposure_mode,
            tls_mode=tls_mode,
            auth_mode=auth_mode,
            cert_id=cert_id,
            tenant_id=tenant_id,
        )

    @staticmethod
    def delete_route(hostname: str, *, client: Client | None = None) -> DeleteIngressRouteResponse:
        return _get_default_client(client=client).delete_ingress_route(hostname)

    @staticmethod
    def lookup(hostname: str, *, client: Client | None = None) -> IngressLookupResponse:
        return _get_default_client(client=client).lookup_ingress(hostname)

    @staticmethod
    def register_domain(hostname: str, *, client: Client | None = None) -> CustomDomainRecord:
        return _get_default_client(client=client).register_ingress_domain(hostname)

    @staticmethod
    def get_domain(hostname: str, *, client: Client | None = None) -> CustomDomainRecord:
        return _get_default_client(client=client).get_ingress_domain(hostname)

    @staticmethod
    def verify_domain(
        hostname: str, txt_token: str, *, client: Client | None = None
    ) -> CustomDomainRecord:
        return _get_default_client(client=client).verify_ingress_domain(hostname, txt_token)

    @staticmethod
    def revoke_domain(hostname: str, *, client: Client | None = None) -> CustomDomainRecord:
        return _get_default_client(client=client).revoke_ingress_domain(hostname)

    @staticmethod
    def set_acme_http01(
        hostname: str,
        token: str,
        key_authorization: str,
        *,
        client: Client | None = None,
    ) -> AcmeChallenge:
        return _get_default_client(client=client).set_acme_http01(
            hostname, token, key_authorization
        )

    @staticmethod
    def lookup_acme_http01(
        hostname: str,
        token: str,
        *,
        client: Client | None = None,
    ) -> AcmeChallenge:
        return _get_default_client(client=client).lookup_acme_http01(hostname, token)

    @staticmethod
    def store_cert(
        cert_id: int | StoreCertificateRequest,
        cert_chain_pem: str | None = None,
        private_key: str | None = None,
        *,
        hostname: str | None = None,
        is_wildcard: bool = False,
        tenant_id: int | None = None,
        expires_at_unix_ms: int | None = None,
        client: Client | None = None,
    ) -> CertificateMetadata:
        return _get_default_client(client=client).store_cert(
            cert_id,
            cert_chain_pem,
            private_key,
            hostname=hostname,
            is_wildcard=is_wildcard,
            tenant_id=tenant_id,
            expires_at_unix_ms=expires_at_unix_ms,
        )

    @staticmethod
    def list_certs(
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> CertificateList:
        return _get_default_client(client=client).list_certs(tenant_id=tenant_id)

    @staticmethod
    def get_cert(
        cert_id: int,
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> CertificateMetadata:
        return _get_default_client(client=client).get_cert(cert_id, tenant_id=tenant_id)


class _TokensNamespace:
    """Service and workspace bearer token management (`rvisor.tokens.*`)."""

    @staticmethod
    def issue_service_token(
        service_id: str,
        *,
        label: str | None = None,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> IssuedServiceToken:
        return _get_default_client(client=client).issue_service_token(
            service_id, label=label, tenant_id=tenant_id
        )

    @staticmethod
    def list_service_tokens(
        service_id: str,
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> ServiceTokenList:
        return _get_default_client(client=client).list_service_tokens(
            service_id, tenant_id=tenant_id
        )

    @staticmethod
    def revoke_service_token(
        service_id: str,
        token_id: str,
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> RevokedServiceToken:
        return _get_default_client(client=client).revoke_service_token(
            service_id, token_id, tenant_id=tenant_id
        )

    @staticmethod
    def issue_workspace_service_token(
        *,
        label: str | None = None,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> IssuedServiceToken:
        return _get_default_client(client=client).issue_workspace_service_token(
            label=label, tenant_id=tenant_id
        )

    @staticmethod
    def list_workspace_service_tokens(
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> ServiceTokenList:
        return _get_default_client(client=client).list_workspace_service_tokens(
            tenant_id=tenant_id
        )

    @staticmethod
    def revoke_workspace_service_token(
        token_id: str,
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
    ) -> RevokedServiceToken:
        return _get_default_client(client=client).revoke_workspace_service_token(
            token_id, tenant_id=tenant_id
        )


class _RvisorNamespace:
    """Namespace exposed via `from rvisor import rvisor`."""

    frontend = _FrontendNamespace()
    aliases = _AliasesNamespace()
    tenants = _TenantsNamespace()
    ingress = _IngressNamespace()
    tokens = _TokensNamespace()

    App = App
    Sandbox = Sandbox
    Tunnel = Tunnel
    TunnelAuth = TunnelAuth
    TunnelCurrent = TunnelCurrent
    TunnelGenerationCurrent = TunnelGenerationCurrent
    TunnelInfo = TunnelInfo
    TunnelList = TunnelList
    DeleteTunnelResponse = DeleteTunnelResponse
    Image = Image
    Snapshot = Snapshot
    ExecResult = ExecResult
    Client = Client
    JobTier = JobTier
    JobRuntime = JobRuntime
    PreemptionOutcome = PreemptionOutcome
    CreateMode = CreateMode
    SnapshotMode = SnapshotMode
    TerminateOutcome = TerminateOutcome
    ExitReason = ExitReason
    SandboxInfo = SandboxInfo
    SandboxExit = SandboxExit
    WorkerInfo = WorkerInfo
    TerminateResponse = TerminateResponse
    HealthStatus = HealthStatus
    FrontendSandboxesSummary = FrontendSandboxesSummary
    FrontendSandboxItem = FrontendSandboxItem
    FrontendSandboxesResponse = FrontendSandboxesResponse
    FrontendSandboxResponse = FrontendSandboxResponse
    FrontendWorkersSummary = FrontendWorkersSummary
    FrontendWorkersResponse = FrontendWorkersResponse
    TierQuotaConfig = TierQuotaConfig
    ShardQuotaUsage = ShardQuotaUsage
    TierQuotaUsage = TierQuotaUsage
    TenantQuotaSnapshot = TenantQuotaSnapshot
    FrontendQuotasResponse = FrontendQuotasResponse
    AliasBinding = AliasBinding
    AliasListResponse = AliasListResponse
    DeleteAliasResponse = DeleteAliasResponse
    ApiKeyMetadata = ApiKeyMetadata
    IssuedApiKey = IssuedApiKey
    TenantRecord = TenantRecord
    IngressRouteRecord = IngressRouteRecord
    DeleteIngressRouteResponse = DeleteIngressRouteResponse
    IngressLookupResponse = IngressLookupResponse
    CustomDomainRecord = CustomDomainRecord
    ServiceAuthMode = ServiceAuthMode
    ServiceTokenMetadata = ServiceTokenMetadata
    IssuedServiceToken = IssuedServiceToken
    ServiceTokenList = ServiceTokenList
    RevokedServiceToken = RevokedServiceToken
    AcmeChallenge = AcmeChallenge
    StoreCertificateRequest = StoreCertificateRequest
    CertificateMetadata = CertificateMetadata
    CertificateList = CertificateList
    FunctionPool = FunctionPool
    FunctionPoolList = FunctionPoolList
    FunctionRevision = FunctionRevision
    FunctionQueueSample = FunctionQueueSample
    FunctionRevisionStatus = FunctionRevisionStatus
    FunctionStatus = FunctionStatus
    RetireFunctionRevisionResponse = RetireFunctionRevisionResponse
    ScaleFunctionResponse = ScaleFunctionResponse
    DeleteFunctionPoolResponse = DeleteFunctionPoolResponse

    # Compute primitives (Issue #210 / #212)
    Function = staticmethod(Function)
    FunctionHandle = FunctionHandle
    FunctionCall = FunctionCall
    Workflow = staticmethod(Workflow)
    WorkflowHandle = WorkflowHandle
    WorkflowRun = WorkflowRun
    WorkflowRunStatus = WorkflowRunStatus
    Step = staticmethod(Step)
    StepHandle = StepHandle
    StepCall = StepCall
    StepRecord = StepRecord
    Cron = Cron
    RetryPolicy = RetryPolicy
    BalancingPolicy = BalancingPolicy
    ExposureMode = ExposureMode
    AuthMode = AuthMode
    ScaleFromZeroConfig = ScaleFromZeroConfig
    ServiceSpec = ServiceSpec
    ServiceHandle = ServiceHandle
    Server = staticmethod(Server)
    ImageBuildStep = ImageBuildStep
    ImageBuildRecipe = ImageBuildRecipe
    validate_schedule = staticmethod(validate_schedule)
    resolve_effective_tier = staticmethod(resolve_effective_tier)

    # Data primitives & client
    Ring = Ring
    Queue = Queue
    Dict = Dict
    Counter = Counter
    Lock = Lock
    RLock = RLock
    RWLock = RWLock
    Future = Future
    FutureHandle = FutureHandle
    FutureControl = FutureControl
    FutureNotification = FutureNotification
    RingEntry = RingEntry
    RingAppendResult = RingAppendResult
    RingSeekResult = RingSeekResult
    RingStats = RingStats
    QueueMessage = QueueMessage
    QueuePutResult = QueuePutResult
    QueueStats = QueueStats
    DictEntry = DictEntry
    DictKeysPage = DictKeysPage
    DictTxPut = DictTxPut
    DictTxDelete = DictTxDelete
    CasResult = CasResult
    LeaseHandle = LeaseHandle
    LeaseInfo = LeaseInfo
    ABSENT = ABSENT
    DataClient = DataClient
    DataSession = DataSession
    Consistency = Consistency
    ObjectKind = ObjectKind
    LockMode = LockMode
    StatusCode = StatusCode

    # Exceptions
    RvisorError = RvisorError
    ConfigurationError = ConfigurationError
    TransportError = TransportError
    ApiError = ApiError
    NotFoundError = NotFoundError
    RevisionConflictError = RevisionConflictError
    TunnelConflictError = TunnelConflictError
    TunnelGenerationConflictError = TunnelGenerationConflictError
    TunnelGoneError = TunnelGoneError
    TunnelLimitError = TunnelLimitError
    TunnelNotTokenAuthError = TunnelNotTokenAuthError
    UnsupportedOperationError = UnsupportedOperationError
    TimeoutError = TimeoutError
    ExecTimeoutError = ExecTimeoutError
    SandboxNotRunningError = SandboxNotRunningError
    ExecLimitError = ExecLimitError
    ExecFailedError = ExecFailedError
    ExecBusyError = ExecBusyError
    DataError = DataError
    DataTimeoutError = DataTimeoutError
    DrainingError = DrainingError
    NotLeaderError = NotLeaderError
    RingLaggedError = RingLaggedError
    LockError = LockError
    LockContendedError = LockContendedError
    LockExpiredError = LockExpiredError
    LockTakenError = LockTakenError
    LockNotHeldError = LockNotHeldError
    FutureResolvedError = FutureResolvedError
    FutureError = FutureError
    CasMismatchError = CasMismatchError
    BoundViolationError = BoundViolationError
    TxConflictError = TxConflictError

    @staticmethod
    def connect(
        url: str | None = None,
        *,
        api_key: str | None = None,
        timeout: float = 30.0,
    ) -> Client:
        """Create an explicit `Client` targeting `url` (or `RVISOR_API_URL`)."""
        return Client(url=url, api_key=api_key, timeout=timeout)

    @staticmethod
    def connect_data(
        url: str | None = None,
        *,
        timeout: float = 30.0,
        pool_size: int = 32,
    ) -> DataClient:
        """Create an explicit binary `RVDT` v2 `DataClient` targeting `url` (or `RVISOR_DATA_URL`)."""
        return DataClient(url=url, timeout=timeout, pool_size=pool_size)

    @staticmethod
    def resolve_data_url(url: str | None = None) -> str:
        """Resolve `url` or `RVISOR_DATA_URL`."""
        return resolve_data_url(url)

    @staticmethod
    def reset_default_data_client() -> None:
        """Close and drop the cached default `DataClient`."""
        reset_default_data_client()

    @staticmethod
    def health(*, client: Client | None = None) -> HealthStatus:
        """Check `GET /healthz` against the active or default client."""
        return _get_default_client(client=client).health()

    @staticmethod
    def workers(*, client: Client | None = None) -> list[WorkerInfo]:
        """List workers via `GET /v1/workers`."""
        return _get_default_client(client=client).list_workers()

    @staticmethod
    def generate_request_id() -> str:
        """Generate a random 32-hex-character idempotency request ID."""
        return generate_request_id()

    @staticmethod
    def reset_default_client() -> None:
        """Close and drop the cached default client."""
        reset_default_client()


rvisor = _RvisorNamespace()
