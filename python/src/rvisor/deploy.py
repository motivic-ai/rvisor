"""Deploy a Python function as a Function pool, and call it from any process.

`deploy_function` stores the function's module, creates the revision's queue and creates or
updates the pool so that its replicas run `python -m rvisor.replica` (see `replica.py`).
`DeployedFunction` is the caller: it asks the API where to send a call, puts the call on that
revision's queue and waits for the replica to resolve the call's `Future`.

Until an image build can run, the module's source travels through the data service and the
image only has to hold Python and this SDK. Arguments and results are pickled.
"""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import inspect
import pickle
import secrets
import sys
import time
from typing import Any, Callable, Mapping

from .client import Client
from .data import Dict, Future, FutureHandle, Queue, get_default_data_client
from .data_client import DataClient
from .errors import ApiError, NotFoundError, RvisorError, RvisorTimeoutError
from .replica import (
    ENV_ENTRY,
    ENV_FUNCTION,
    ENV_NAMESPACE,
    ENV_QUEUE,
    ENV_SOURCE,
    MAX_CALL_SECONDS,
    SOURCE_KEY,
    decode_result,
    encode_call,
    namespace_for_tenant,
)
from .sdk import _get_default_client
from .types import FunctionPool, validate_function_name


class FunctionCallError(RvisorError):
    """A deployed function raised, or its replica could not run the call. `job_id` is the
    replica job that answered (`""` when none did)."""

    def __init__(self, message: str, *, job_id: str = "", attempts: int = 0) -> None:
        super().__init__(message)
        self.job_id = job_id
        self.attempts = attempts


class FunctionDeadlineError(FunctionCallError, RvisorTimeoutError):
    """The call had no result at its deadline."""


@dataclass(frozen=True)
class CallResult:
    """What a call returned, the replica job that ran it, and how many times the call had been
    delivered to a replica when it ran (1 unless a replica died holding it)."""

    value: Any
    job_id: str
    attempts: int


_COME_BACK = ("queue_full", "replica_spawn_exhausted")


def _tenant_of(client: Client, tenant_id: int | None) -> int:
    if tenant_id is not None:
        return int(tenant_id)
    if hasattr(client, "frontend_quotas"):
        quotas = client.frontend_quotas().quotas  # type: ignore[attr-defined]
    else:
        from .admin import AdminClient
        quotas = AdminClient.frontend_quotas(client).quotas  # type: ignore[arg-type]
    if len(quotas) != 1:
        raise ValueError("this API key is not one tenant's: pass `tenant_id`")
    return quotas[0].tenant_id


def deploy_function(
    fn: Callable[..., Any],
    *,
    image: str,
    name: str | None = None,
    python: str = "python3",
    env: Mapping[str, str] | None = None,
    tenant_id: int | None = None,
    client: Client | None = None,
    data_client: DataClient | None = None,
    **pool: Any,
) -> FunctionPool:
    """Deploy `fn` (a function, or what `@app.function()` returned) as the next revision of the
    Function pool `name`, creating the pool if it is new.

    `image` must hold `python` and this SDK; `env` is added to the replica's environment, for
    example `PYTHONPATH`. `pool` is passed on to the pool's settings
    (`min_replicas`, `max_replicas`, `cpu_millis`, ...). The whole module `fn` is defined in is
    deployed, and it is run in the replica under another name than `__main__`.
    """
    target = getattr(fn, "_fn", fn)
    name = validate_function_name(name or target.__name__.replace("_", "-").lower())
    module = sys.modules[target.__module__]
    found = getattr(module, target.__name__, None)
    if getattr(found, "_fn", found) is not target:
        raise ValueError(f"`{target.__name__}` must be defined at the top level of its module to be deployed")
    source = inspect.getsource(module).encode("utf-8")

    api = _get_default_client(client=client)
    data = get_default_data_client(data_client=data_client)
    tenant = _tenant_of(api, tenant_id)
    namespace = namespace_for_tenant(tenant)

    digest = hashlib.sha256(source).hexdigest()[:16]
    source_name = f"fn/{name}/src/{digest}"
    Dict(source_name, namespace=namespace, codec="bytes", data_client=data).put(SOURCE_KEY, source)
    # A revision that changes what runs must bring a queue no earlier revision used.
    queue_name = f"fn/{name}/q/{digest}-{secrets.token_hex(4)}"
    queue = Queue(queue_name, namespace=namespace, codec="bytes", data_client=data)

    spec = dict(
        image=image,
        argv=[python, "-m", "rvisor.replica"],
        env={
            **(env or {}),
            ENV_FUNCTION: name,
            ENV_NAMESPACE: namespace,
            ENV_QUEUE: queue_name,
            ENV_SOURCE: source_name,
            ENV_ENTRY: target.__name__,
        },
        queue_object_id=queue.object_id,
    )
    scope = {} if tenant_id is None else {"tenant_id": tenant_id}
    try:
        existing = api.get_function(name, **scope)
    except NotFoundError:
        return api.create_function(name, **spec, **scope, **pool)
    return api.update_function(name, **spec, **scope, expected_revision=existing.next_revision, **pool)


class DeployedCall:
    """A call that was sent; `result()` waits for it."""

    def __init__(self, function: str, call_id: str, future: FutureHandle, deadline: float, data: DataClient) -> None:
        self.function, self.call_id = function, call_id
        self._future, self._deadline, self._data = future, deadline, data

    def result(self) -> CallResult:
        """Wait until the call's deadline. Raises `FunctionDeadlineError` if there is no result
        by then (the replica stops the call at the same moment), and `FunctionCallError` if the
        function raised."""
        try:
            raw = self._future.get(timeout=max(self._deadline - time.monotonic(), 0.0))
        except RvisorTimeoutError:
            raise FunctionDeadlineError(f"{self.function}: no result at the deadline (call {self.call_id})") from None
        finally:
            try:
                self._data.delete_object(self._future.object_id)
            except RvisorError:
                pass
        answer = decode_result(raw)
        stamp = {"job_id": answer["job_id"], "attempts": answer["attempts"]}
        if answer["ok"]:
            return CallResult(pickle.loads(answer["payload"]), **stamp)
        raise FunctionCallError(f"{self.function}: " + bytes(answer["payload"]).decode("utf-8", "replace"), **stamp)

    def get(self) -> Any:
        return self.result().value


class DeployedFunction:
    """A deployed Function, looked up by name: `DeployedFunction("add").remote(1, 2)`."""

    def __init__(self, name: str, *, tenant_id: int | None = None, client: Client | None = None,
                 data_client: DataClient | None = None) -> None:
        self.name = validate_function_name(name)
        self._client = _get_default_client(client=client)
        self._data = get_default_data_client(data_client=data_client)
        self._tenant_id = tenant_id
        self._namespace: str | None = None
        self._admission: Any = None
        self._admitted_until: float = 0.0
        self._default_timeout: float = 30.0

    def with_options(self, *, timeout: float | None = None) -> DeployedFunction:
        """Return a copy of this handle with updated invocation options."""
        clone = DeployedFunction(
            self.name,
            tenant_id=self._tenant_id,
            client=self._client,
            data_client=self._data,
        )
        clone._namespace = self._namespace
        clone._admission = self._admission
        clone._admitted_until = self._admitted_until
        clone._default_timeout = self._default_timeout if timeout is None else float(timeout)
        return clone

    def _queue_object_id(self, deadline: float) -> int:
        """The current revision's queue. While replicas are ready the API's answer is reused
        for as long as it says, so a warm call costs no extra round trip. A refusal that says
        when to come back (a full queue, no replica could be started) is asked again then, if
        that is before `deadline`."""
        if self._admission is not None and time.monotonic() < self._admitted_until:
            return self._admission.queue_object_id
        scope = {} if self._tenant_id is None else {"tenant_id": self._tenant_id}
        while True:
            try:
                self._admission = self._client.admit_function(self.name, **scope)
                break
            except ApiError as refused:
                wait = refused.retry_after_s
                if refused.code not in _COME_BACK or wait is None or time.monotonic() + wait >= deadline:
                    raise
                time.sleep(max(wait, 0.05))
        self._admitted_until = time.monotonic() + self._admission.valid_for_ms / 1000.0
        return self._admission.queue_object_id

    def spawn(self, *args: Any, _deadline: float | None = None, **kwargs: Any) -> DeployedCall:
        """Send a call and return at once. Use `.with_options(timeout=...)` to set timeout."""
        eff_timeout = self._default_timeout if _deadline is None else _deadline
        if not 0 < eff_timeout <= MAX_CALL_SECONDS:
            raise ValueError(f"timeout must be in (0, {MAX_CALL_SECONDS:g}] seconds")
        deadline = time.monotonic() + eff_timeout
        if self._namespace is None:
            self._namespace = namespace_for_tenant(_tenant_of(self._client, self._tenant_id))
        queue_object_id = self._queue_object_id(deadline)
        call_id = secrets.token_hex(8)
        future_name = f"fn/{self.name}/call/{call_id}"
        fut = Future(future_name, namespace=self._namespace, codec="bytes", data_client=self._data)
        self._data.queue_put(queue_object_id, [encode_call(
            call_id=call_id,
            future=future_name,
            args=pickle.dumps((args, kwargs), protocol=pickle.HIGHEST_PROTOCOL),
            deadline_unix_ms=int((time.time() + eff_timeout) * 1000),
        )])
        return DeployedCall(self.name, call_id, fut.read_handle(), deadline, self._data)

    def call(self, *args: Any, _deadline: float | None = None, **kwargs: Any) -> CallResult:
        """Call and wait; the result names the replica job that ran it."""
        return self.spawn(*args, _deadline=_deadline, **kwargs).result()

    def remote(self, *args: Any, _deadline: float | None = None, **kwargs: Any) -> Any:
        """Call and wait for the value."""
        return self.call(*args, _deadline=_deadline, **kwargs).value
