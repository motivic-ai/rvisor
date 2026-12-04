"""What a Function replica runs in its guest: `python -m rvisor.replica`.

A replica serves the queue of one revision of one deployed Function. `deploy_function` writes
everything it needs into its environment: the tenant's data namespace, the queue's name, the
object that holds the module's source and the name of the function in it. The replica opens
those by name, because a guest may open only objects it names in its tenant's namespace.

One call runs at a time, in the main thread, so that a deadline can interrupt it.
"""

from __future__ import annotations

from contextlib import contextmanager
from dataclasses import dataclass
import functools
import math
import os
import pickle
import signal
import sys
import time
import types
from typing import Any, Callable, Iterator, Sequence

from .data import Dict, Future, Queue
from .data_client import DataClient
from .errors import FutureResolvedError, RvisorError

ENV_FUNCTION = "RVISOR_FUNCTION_NAME"
ENV_NAMESPACE = "RVISOR_FUNCTION_NAMESPACE"
ENV_QUEUE = "RVISOR_FUNCTION_QUEUE"
ENV_SOURCE = "RVISOR_FUNCTION_SOURCE"
ENV_ENTRY = "RVISOR_FUNCTION_ENTRY"
# Set by tests and by a replica that runs outside a guest; a guest reads `JOB_ID_FILE`.
ENV_JOB_ID = "RVISOR_REPLICA_JOB_ID"
JOB_ID_FILE = "/run/rvisor/meta/job_id"
SOURCE_KEY = "source"
# A call is hidden from other replicas for this long once one has taken it, so no call may ask
# for a longer deadline. If the replica dies, the call is delivered again after it.
MAX_CALL_SECONDS = 300.0
_POLL_SECONDS = 1.0
_BATCHED_ATTR = "__rvisor_batched__"


@dataclass(frozen=True)
class BatchedConfig:
    """Configuration attached by `@rvisor.batched` for replica-side dynamic batching."""

    max_batch_size: int = 32
    wait_ms: float = 20.0

    def __post_init__(self) -> None:
        if isinstance(self.max_batch_size, bool) or not isinstance(self.max_batch_size, int):
            raise TypeError(f"max_batch_size must be an int >= 1, got {self.max_batch_size!r}")
        if self.max_batch_size < 1:
            raise ValueError(f"max_batch_size must be >= 1, got {self.max_batch_size!r}")
        if isinstance(self.wait_ms, bool) or not isinstance(self.wait_ms, (int, float)):
            raise TypeError(f"wait_ms must be a finite number >= 0, got {self.wait_ms!r}")
        wait = float(self.wait_ms)
        if not math.isfinite(wait) or wait < 0.0:
            raise ValueError(f"wait_ms must be finite and >= 0, got {self.wait_ms!r}")
        object.__setattr__(self, "wait_ms", wait)


def _attach_batched(fn: Callable[..., Any], config: BatchedConfig) -> Callable[..., Any]:
    try:
        setattr(fn, _BATCHED_ATTR, config)
    except (AttributeError, TypeError):
        @functools.wraps(fn)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            return fn(*args, **kwargs)

        setattr(wrapper, _BATCHED_ATTR, config)
        return wrapper
    inner = getattr(fn, "_fn", None)
    if inner is not None and inner is not fn:
        try:
            setattr(inner, _BATCHED_ATTR, config)
        except (AttributeError, TypeError):
            pass
    return fn


def batched(
    max_batch_size: int | Callable[..., Any] = 32,
    wait_ms: float = 20.0,
) -> Any:
    """Mark a deployed Function for replica-side dynamic request batching.

    Supports both `@rvisor.batched` and `@rvisor.batched(max_batch_size=32, wait_ms=20)`.
    """
    if callable(max_batch_size):
        return _attach_batched(max_batch_size, BatchedConfig(wait_ms=wait_ms))
    config = BatchedConfig(max_batch_size=max_batch_size, wait_ms=wait_ms)

    def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
        if not callable(fn):
            raise TypeError(f"@rvisor.batched requires a callable, got {type(fn).__name__}")
        return _attach_batched(fn, config)

    return decorator


def batched_config(fn: Any) -> BatchedConfig | None:
    """Return `BatchedConfig` attached to `fn` or its wrapped `_fn`/`__wrapped__` target."""
    seen: set[int] = set()
    queue: list[Any] = [fn]
    while queue:
        cur = queue.pop(0)
        if cur is None or id(cur) in seen:
            continue
        seen.add(id(cur))
        cfg = getattr(cur, _BATCHED_ATTR, None)
        if isinstance(cfg, BatchedConfig):
            return cfg
        for attr in ("_fn", "__wrapped__"):
            nxt = getattr(cur, attr, None)
            if nxt is not None and id(nxt) not in seen:
                queue.append(nxt)
    return None


def namespace_for_tenant(tenant_id: int) -> str:
    """The data namespace a tenant's jobs are confined to."""
    return f"tenant-{int(tenant_id)}"


def encode_call(*, call_id: str, future: str, args: bytes, deadline_unix_ms: int) -> bytes:
    """A queue item: which named `Future` to resolve, the pickled `(args, kwargs)`, and when the
    caller stops waiting."""
    return pickle.dumps(
        {"call_id": call_id, "future": future, "args": args, "deadline_unix_ms": int(deadline_unix_ms)},
        protocol=pickle.HIGHEST_PROTOCOL,
    )


def encode_result(*, ok: bool, payload: bytes, job_id: str, attempts: int) -> bytes:
    """What a call's `Future` resolves to: the pickled return value, or the error's text, with
    the replica job that ran the call and how many times the call had been delivered."""
    return pickle.dumps(
        {"ok": bool(ok), "payload": payload, "job_id": job_id, "attempts": int(attempts)},
        protocol=pickle.HIGHEST_PROTOCOL,
    )


def decode_result(raw: bytes) -> dict[str, Any]:
    result = pickle.loads(raw)
    if not isinstance(result, dict) or not {"ok", "payload", "job_id", "attempts"} <= set(result):
        raise ValueError("not a Function call result")
    return result


def replica_job_id() -> str:
    """The job this process runs in, or `""` outside a guest."""
    given = os.environ.get(ENV_JOB_ID)
    if given:
        return given
    try:
        with open(JOB_ID_FILE, encoding="ascii") as f:
            return f.read().strip()
    except OSError:
        return ""


def load_entry(source: str, entry: str, function: str) -> Callable[..., Any]:
    """Run the deployed module's source and return the function it defines as `entry`.

    The module is not `__main__`, so what the source guards with `if __name__ == "__main__"`
    (the deploy itself, usually) does not run in the replica.
    """
    module = types.ModuleType("rvisor_deployed_" + function.replace("-", "_"))
    module.__file__ = f"<deployed {function}>"
    sys.modules[module.__name__] = module
    exec(compile(source, module.__file__, "exec"), module.__dict__)  # noqa: S102 - the tenant's own code
    found = getattr(module, entry)
    # `@app.function()` leaves a handle under the function's name.
    target = getattr(found, "_fn", found)
    if not callable(target):
        raise TypeError(f"`{entry}` in the deployed module is not callable")
    cfg = batched_config(found)
    if cfg is not None and batched_config(target) is None:
        target = _attach_batched(target, cfg)
    return target


class _DeadlinePassed(BaseException):
    """Raised in the running call by the alarm. Not an `Exception`, so that user code which
    catches `Exception` does not swallow it."""


@contextmanager
def _alarm(seconds: float) -> Iterator[None]:
    def on_alarm(signum: int, frame: Any) -> None:
        raise _DeadlinePassed

    previous = signal.signal(signal.SIGALRM, on_alarm)
    signal.setitimer(signal.ITIMER_REAL, seconds)
    try:
        yield
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def run_call(fn: Callable[..., Any], raw: bytes, *, attempts: int, namespace: str, job_id: str,
             data_client: DataClient | None = None) -> bool:
    """Run one queue item and resolve its `Future`. False if nothing was run: the item was not
    a call, or its deadline had passed. A call that is still running at its deadline is
    interrupted and resolves nothing, because its caller has stopped waiting and has removed the
    `Future`."""
    try:
        call = pickle.loads(raw)
        future, args_bytes, deadline_ms = call["future"], call["args"], int(call["deadline_unix_ms"])
    except Exception:  # noqa: BLE001 - anything may be on a queue
        return False
    remaining = deadline_ms / 1000.0 - time.time()
    if remaining <= 0:
        return False
    try:
        with _alarm(remaining):
            args, kwargs = pickle.loads(args_bytes)
            value = fn(*args, **kwargs)
        ok, payload = True, pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL)
    except _DeadlinePassed:
        return True
    except Exception as exc:  # noqa: BLE001 - the caller gets the error
        ok, payload = False, f"{type(exc).__name__}: {exc}".encode("utf-8", "replace")
    control = Future(future, namespace=namespace, codec="bytes", data_client=data_client)
    try:
        control.result(encode_result(ok=ok, payload=payload, job_id=job_id, attempts=attempts))
    except FutureResolvedError:
        pass
    return True


def _resolve_future(
    future: str,
    *,
    ok: bool,
    payload: bytes,
    job_id: str,
    attempts: int,
    namespace: str,
    data_client: DataClient | None,
) -> bool:
    try:
        control = Future(future, namespace=namespace, codec="bytes", data_client=data_client)
        control.result(encode_result(ok=ok, payload=payload, job_id=job_id, attempts=attempts))
        return True
    except FutureResolvedError:
        return True
    except RvisorError as exc:
        print(f"rvisor.replica: call not finished: {exc}", file=sys.stderr, flush=True)
        return False


def _error_payload(exc: Exception) -> bytes:
    return f"{type(exc).__name__}: {exc}".encode("utf-8", "replace")


@dataclass(frozen=True)
class _PreparedCall:
    index: int
    future: str
    args: tuple[Any, ...]
    kwargs: dict[str, Any]
    deadline_s: float
    attempts: int


def _collect_batch(
    queue: Queue,
    first_msg: Any,
    config: BatchedConfig,
    *,
    stopped: Callable[[], bool],
) -> list[Any]:
    messages = [first_msg]
    if config.max_batch_size <= 1:
        return messages
    if config.wait_ms == 0.0:
        while len(messages) < config.max_batch_size and not stopped():
            try:
                nxt = queue.get(block=False, visibility_timeout=MAX_CALL_SECONDS)
            except RvisorError as exc:
                print(f"rvisor.replica: queue read failed during batch fill: {exc}", file=sys.stderr, flush=True)
                break
            if nxt is None:
                break
            messages.append(nxt)
        return messages

    deadline = time.monotonic() + config.wait_ms / 1000.0
    while len(messages) < config.max_batch_size and not stopped():
        remaining_s = deadline - time.monotonic()
        if remaining_s <= 0.0:
            break
        try:
            nxt = queue.get(timeout=remaining_s, visibility_timeout=MAX_CALL_SECONDS)
        except RvisorError as exc:
            print(f"rvisor.replica: queue read failed during batch fill: {exc}", file=sys.stderr, flush=True)
            break
        if nxt is None:
            break
        messages.append(nxt)
    return messages


def run_batch(
    fn: Callable[..., Any],
    items: Sequence[tuple[bytes, int]],
    *,
    namespace: str,
    job_id: str,
    data_client: DataClient | None = None,
) -> tuple[int, set[int]]:
    """Run a coalesced batch of `(raw, attempts)` queue items and resolve each caller's `Future`.

    Returns `(served_count, failed_indices)` where `failed_indices` are item positions whose
    `Future` resolution failed with `RvisorError` and should be nacked rather than acked.
    """
    served = 0
    failed: set[int] = set()
    groups: dict[tuple[int, tuple[str, ...]], list[_PreparedCall]] = {}

    for idx, (raw, attempts) in enumerate(items):
        try:
            call = pickle.loads(raw)
            future, args_bytes, deadline_ms = call["future"], call["args"], int(call["deadline_unix_ms"])
        except Exception:  # noqa: BLE001 - anything may be on a queue
            continue
        deadline_s = deadline_ms / 1000.0
        if deadline_s <= time.time():
            continue
        try:
            args, kwargs = pickle.loads(args_bytes)
            if not isinstance(args, (tuple, list)) or not isinstance(kwargs, dict):
                raise TypeError("call arguments must be a (args, kwargs) pair")
            if not all(isinstance(k, str) for k in kwargs):
                raise TypeError("keyword argument names must be strings")
            args_tuple = tuple(args)
            kw_keys = tuple(sorted(kwargs.keys()))
        except Exception as exc:  # noqa: BLE001 - isolate bad args to this caller
            if _resolve_future(
                future,
                ok=False,
                payload=_error_payload(exc),
                job_id=job_id,
                attempts=attempts,
                namespace=namespace,
                data_client=data_client,
            ):
                served += 1
            else:
                failed.add(idx)
            continue
        sig = (len(args_tuple), kw_keys)
        groups.setdefault(sig, []).append(
            _PreparedCall(
                index=idx,
                future=future,
                args=args_tuple,
                kwargs=kwargs,
                deadline_s=deadline_s,
                attempts=attempts,
            )
        )

    for (arity, kw_keys), group in groups.items():
        now = time.time()
        active = [item for item in group if item.deadline_s > now]
        if not active:
            continue
        max_remaining = max(item.deadline_s - now for item in active)
        batched_args = [[item.args[i] for item in active] for i in range(arity)]
        batched_kwargs = {k: [item.kwargs[k] for item in active] for k in kw_keys}

        try:
            with _alarm(max_remaining):
                results = fn(*batched_args, **batched_kwargs)
            if not isinstance(results, (list, tuple)):
                raise ValueError(
                    f"batched function must return a list or tuple of length {len(active)}, "
                    f"got {type(results).__name__}"
                )
            if len(results) != len(active):
                raise ValueError(
                    f"batched function returned {len(results)} results for a batch of {len(active)} calls"
                )
        except _DeadlinePassed:
            served += len(active)
            continue
        except Exception as exc:  # noqa: BLE001 - fan out to every caller in this sub-batch
            err_payload = _error_payload(exc)
            for item in active:
                if _resolve_future(
                    item.future,
                    ok=False,
                    payload=err_payload,
                    job_id=job_id,
                    attempts=item.attempts,
                    namespace=namespace,
                    data_client=data_client,
                ):
                    served += 1
                else:
                    failed.add(item.index)
            continue

        for item, value in zip(active, results):
            try:
                ok, payload = True, pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL)
            except Exception as exc:  # noqa: BLE001 - isolate unpicklable result to this caller
                ok, payload = False, _error_payload(exc)
            if _resolve_future(
                item.future,
                ok=ok,
                payload=payload,
                job_id=job_id,
                attempts=item.attempts,
                namespace=namespace,
                data_client=data_client,
            ):
                served += 1
            else:
                failed.add(item.index)

    return served, failed


def serve(fn: Callable[..., Any], queue: Queue, *, namespace: str, job_id: str, stopped: Callable[[], bool],
          data_client: DataClient | None = None) -> int:
    """Take calls from `queue` until `stopped()`; the call in hand is finished first. Returns
    how many calls were run."""
    served = 0
    batch_cfg = batched_config(fn)
    while not stopped():
        try:
            msg = queue.get(timeout=_POLL_SECONDS, visibility_timeout=MAX_CALL_SECONDS)
        except RvisorError as exc:
            print(f"rvisor.replica: queue read failed: {exc}", file=sys.stderr, flush=True)
            time.sleep(_POLL_SECONDS)
            continue
        if msg is None:
            continue
        if batch_cfg is None:
            try:
                ran = run_call(fn, msg.value, attempts=msg.attempts, namespace=namespace, job_id=job_id, data_client=data_client)
                served += ran
                msg.ack()
            except RvisorError as exc:
                # The data service refused or was not there: leave the call for another delivery.
                print(f"rvisor.replica: call not finished: {exc}", file=sys.stderr, flush=True)
                try:
                    msg.nack()
                except RvisorError:
                    pass
            continue

        messages = _collect_batch(queue, msg, batch_cfg, stopped=stopped)
        served_now, failed = run_batch(
            fn,
            [(m.value, m.attempts) for m in messages],
            namespace=namespace,
            job_id=job_id,
            data_client=data_client,
        )
        served += served_now
        for idx, item_msg in enumerate(messages):
            try:
                if idx in failed:
                    item_msg.nack()
                else:
                    item_msg.ack()
            except RvisorError as exc:
                print(f"rvisor.replica: queue ack/nack failed: {exc}", file=sys.stderr, flush=True)
    return served


def main() -> int:
    env = os.environ
    try:
        function, namespace, queue_name = env[ENV_FUNCTION], env[ENV_NAMESPACE], env[ENV_QUEUE]
        source_name, entry = env[ENV_SOURCE], env[ENV_ENTRY]
    except KeyError as missing:
        print(f"rvisor.replica: {missing.args[0]} is not set; a replica is started by a deployed Function", file=sys.stderr)
        return 2
    stop: list[bool] = []
    signal.signal(signal.SIGTERM, lambda signum, frame: stop.append(True))
    source = Dict(source_name, namespace=namespace, codec="bytes").get(SOURCE_KEY)
    if source is None:
        print(f"rvisor.replica: no source in `{source_name}`", file=sys.stderr)
        return 1
    fn = load_entry(bytes(source).decode("utf-8"), entry, function)
    queue = Queue(queue_name, namespace=namespace, codec="bytes")
    job_id = replica_job_id()
    print(f"rvisor.replica: serving {function} in job {job_id or '?'}", file=sys.stderr, flush=True)
    served = serve(fn, queue, namespace=namespace, job_id=job_id, stopped=lambda: bool(stop))
    print(f"rvisor.replica: stopping after {served} calls", file=sys.stderr, flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
