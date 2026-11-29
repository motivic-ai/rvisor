"""Modal-inspired high-level Python SDK surface (`from rvisor import rvisor`)."""

from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from functools import wraps
import math
import threading
from typing import Any, Callable, Iterator, Mapping, Sequence, TypeVar

from .client import Client, generate_request_id, resolve_api_key, resolve_api_url
from .errors import (
    ApiError,
    ConfigurationError,
    NotFoundError,
    RvisorError,
    TimeoutError,
    TransportError,
    UnsupportedOperationError,
)
from .types import (
    CreateMode,
    ExecResult,
    ExitReason,
    HealthStatus,
    JobTier,
    PreemptionOutcome,
    SandboxExit,
    SandboxInfo,
    Snapshot,
    SnapshotMode,
    TerminateOutcome,
    TerminateResponse,
    WorkerInfo,
    validate_digest,
    validate_job_id,
)


_T = TypeVar("_T")


@dataclass
class _AppRunFrame:
    """Per-run isolated state for `with app.run():` (thread- and nested-run-safe)."""

    app: App
    client: Client
    tracked_sandboxes: list[Sandbox] = field(default_factory=list)
    lock: threading.Lock = field(default_factory=threading.Lock)

    def track(self, sb: Sandbox) -> None:
        with self.lock:
            self.tracked_sandboxes.append(sb)

    def snapshot_tracked(self) -> list[Sandbox]:
        with self.lock:
            return list(self.tracked_sandboxes)


# Active `App.run()` frame (isolated per thread / asyncio task / nested block).
_ACTIVE_FRAME: ContextVar[_AppRunFrame | None] = ContextVar("rvisor_active_frame", default=None)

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

    url = resolve_api_url(app._url if app is not None else None)
    key = resolve_api_key(app._api_key if app is not None else None)
    cache_key = (url, key)
    with _DEFAULT_CLIENT_LOCK:
        if _DEFAULT_CLIENT is not None and _DEFAULT_CLIENT_KEY == cache_key:
            return _DEFAULT_CLIENT
        # Construct the new client BEFORE closing the old one so invalid config
        # never poisons the cached default client.
        new_client = Client(url=url, api_key=key)
        old_client = _DEFAULT_CLIENT
        _DEFAULT_CLIENT = new_client
        _DEFAULT_CLIENT_KEY = cache_key
    if old_client is not None:
        old_client.close()
    return new_client


def reset_default_client() -> None:
    """Close and clear the cached default process-wide client."""
    global _DEFAULT_CLIENT_KEY, _DEFAULT_CLIENT
    with _DEFAULT_CLIENT_LOCK:
        old = _DEFAULT_CLIENT
        _DEFAULT_CLIENT = None
        _DEFAULT_CLIENT_KEY = None
    if old is not None:
        old.close()


@dataclass(frozen=True)
class Image:
    """Image, cold-boot spec, or snapshot descriptor for launching a `Sandbox`."""

    name: str | None = None
    image_digest: str | None = None
    spec_digest: str | None = None
    manifest_digest: str | None = None

    @classmethod
    def ubuntu_slim(cls, tag: str = "latest") -> Image:
        """Default lightweight Ubuntu image reference."""
        return cls(name=f"ubuntu-slim:{tag}")

    @classmethod
    def from_name(cls, ref: str) -> Image:
        """Reference an image by registry name/tag (for example, `'python:3.12-slim'`)."""
        trimmed = ref.strip()
        if not trimmed:
            raise ValueError("image reference must not be empty")
        return cls(name=trimmed)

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


class Sandbox:
    """High-level handle to a running (or exited) rvisor sandbox.

    Supports Modal-style zero-arg construction (`sb = rvisor.Sandbox()`),
    context-manager cleanup (`with rvisor.Sandbox() as sb:`), explicit factory
    methods (`Sandbox.create`, `Sandbox.from_id`, `Sandbox.resume`, `Sandbox.list`),
    and lifecycle operations (`exec`, `snapshot`, `fork`, `terminate`, `wait`).
    """

    def __init__(
        self,
        *,
        image: Image | Snapshot | str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome = PreemptionOutcome.MOVE,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        shape_class: int | None = None,
        deadline_unix_ms: int | None = None,
        request_id: str | None = None,
        manifest_digest: str | None = None,
        spec_digest: str | None = None,
        image_digest: str | None = None,
        wait_ready: bool | None = None,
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
            self._info = self._client.create_sandbox(
                request_id=request_id,
                mode=CreateMode.CREATE,
                manifest_digest=m_dig,
                spec_digest=s_dig,
                image_digest=i_dig,
                image=img_name,
                tier=tier,
                preemption_outcome=preemption_outcome,
                cpu_millis=cpu_millis,
                memory_mib=memory_mib,
                shape_class=shape_class,
                deadline_unix_ms=deadline_unix_ms,
                wait_ready=wait_ready,
            )

        if _track and self._frame is not None:
            self._frame.track(self)

    @classmethod
    def create(
        cls,
        *,
        image: Image | Snapshot | str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome = PreemptionOutcome.MOVE,
        cpu_millis: int | None = None,
        memory_mib: int | None = None,
        shape_class: int | None = None,
        deadline_unix_ms: int | None = None,
        request_id: str | None = None,
        manifest_digest: str | None = None,
        spec_digest: str | None = None,
        image_digest: str | None = None,
        wait_ready: bool | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Create and return a new `Sandbox`."""
        return cls(
            image=image,
            tier=tier,
            preemption_outcome=preemption_outcome,
            cpu_millis=cpu_millis,
            memory_mib=memory_mib,
            shape_class=shape_class,
            deadline_unix_ms=deadline_unix_ms,
            request_id=request_id,
            manifest_digest=manifest_digest,
            spec_digest=spec_digest,
            image_digest=image_digest,
            wait_ready=wait_ready,
            app=app,
            client=client,
        )

    @classmethod
    def from_id(cls, job_id: str, *, client: Client | None = None) -> Sandbox:
        """Attach to an existing sandbox by `<shard>:<sequence>` job ID.

        Does NOT register the attached sandbox for `App.run()` auto-termination.
        """
        c = _get_default_client(client=client)
        info = c.get_sandbox(validate_job_id(job_id))
        return cls(client=c, _info=info, _track=False)

    @classmethod
    def resume(
        cls,
        job_id: str,
        *,
        request_id: str | None = None,
        tier: str | JobTier = JobTier.ON_DEMAND,
        preemption_outcome: str | PreemptionOutcome = PreemptionOutcome.MOVE,
        wait_ready: bool | None = None,
        app: App | None = None,
        client: Client | None = None,
    ) -> Sandbox:
        """Resume a previously stopped sandbox by job ID."""
        c = _get_default_client(client=client, app=app)
        info = c.create_sandbox(
            request_id=request_id,
            mode=CreateMode.RESUME,
            job_id=validate_job_id(job_id),
            tier=tier,
            preemption_outcome=preemption_outcome,
            wait_ready=wait_ready,
        )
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
        """Canonical `<shard>:<sequence>` job identifier."""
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
    def exit(self) -> SandboxExit | None:
        return self._info.exit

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

    def exec(
        self,
        *cmd: str | Sequence[str],
        env: Mapping[str, str] | None = None,
        workdir: str | None = None,
        timeout: float | None = None,
        snapshot: bool = False,
    ) -> ExecResult:
        """Execute a command inside this sandbox (M2+).

        Accepts either `sb.exec("echo", "hello")` or `sb.exec(["echo", "hello"])`.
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

        timeout_ms: int | None = None
        if timeout is not None:
            if isinstance(timeout, bool) or not math.isfinite(float(timeout)) or float(timeout) <= 0.0:
                raise ValueError(f"exec timeout must be positive and finite, got {timeout!r}")
            timeout_ms = max(1, int(round(float(timeout) * 1000.0)))

        return self._client.exec_sandbox(
            self._info.job_id,
            argv,
            env=env,
            workdir=workdir,
            timeout_ms=timeout_ms,
            snapshot=snapshot,
        )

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
    ) -> SandboxInfo:
        """Wait for the sandbox to exit and return the final `SandboxInfo`."""
        self._info = self._client.wait_for_exit(
            self._info.job_id,
            timeout=timeout,
            poll_interval=poll_interval,
        )
        return self._info

    def __enter__(self) -> Sandbox:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        try:
            self.terminate()
        except NotFoundError:
            pass
        except RvisorError:
            # Never mask an active exception raised inside the `with` block.
            if exc_type is None:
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
        cleanup_on_exit: bool = True,
    ) -> None:
        self.name = name
        self._url = url
        self._api_key = api_key
        self._cleanup_on_exit = cleanup_on_exit
        self._functions: dict[str, Callable[..., Any]] = {}

    @property
    def sandboxes(self) -> list[Sandbox]:
        """Sandboxes created/forked/resumed within the current active `app.run()` frame."""
        frame = _ACTIVE_FRAME.get()
        if frame is not None and frame.app is self:
            return frame.snapshot_tracked()
        return []

    def sandbox(self, **kwargs: Any) -> Sandbox:
        """Create a sandbox scoped to this `App`."""
        kwargs.setdefault("app", self)
        return Sandbox(**kwargs)

    @contextmanager
    def run(self, *, client: Client | None = None) -> Iterator[App]:
        """Run a block with this `App` active, cleaning up newly owned sandboxes on exit."""
        owns_client = client is None
        active_client = (
            client
            if client is not None
            else Client(url=self._url, api_key=self._api_key)
        )
        frame = _AppRunFrame(app=self, client=active_client)
        token = _ACTIVE_FRAME.set(frame)
        try:
            yield self
        finally:
            _ACTIVE_FRAME.reset(token)
            if self._cleanup_on_exit:
                for sb in reversed(frame.snapshot_tracked()):
                    if sb._terminated_locally or sb.info.is_exited:
                        continue
                    try:
                        sb.terminate()
                    except RvisorError:
                        pass
            if owns_client:
                active_client.close()

    def function(self, fn: Callable[..., _T] | None = None) -> Any:
        """Register a function that automatically executes inside `with self.run():`."""

        def decorator(func: Callable[..., _T]) -> Callable[..., _T]:
            @wraps(func)
            def wrapper(*args: Any, **kwargs: Any) -> _T:
                with self.run():
                    return func(*args, **kwargs)

            self._functions[func.__name__] = wrapper
            return wrapper

        if fn is not None:
            return decorator(fn)
        return decorator

    def __call__(self, fn: Callable[..., _T]) -> Callable[..., _T]:
        """Allow `@rvisor.App("name")` to be used directly as a function decorator."""
        return self.function(fn)


class _RvisorNamespace:
    """Namespace exposed via `from rvisor import rvisor`."""

    App = App
    Sandbox = Sandbox
    Image = Image
    Snapshot = Snapshot
    ExecResult = ExecResult
    Client = Client
    JobTier = JobTier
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

    # Exceptions
    RvisorError = RvisorError
    ConfigurationError = ConfigurationError
    TransportError = TransportError
    ApiError = ApiError
    NotFoundError = NotFoundError
    UnsupportedOperationError = UnsupportedOperationError
    TimeoutError = TimeoutError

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
