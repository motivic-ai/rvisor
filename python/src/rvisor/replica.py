"""What a Function replica runs in its guest: `python -m rvisor.replica`.

A replica serves the queue of one revision of one deployed Function. `deploy_function` writes
everything it needs into its environment: the tenant's data namespace, the queue's name, the
object that holds the module's source and the name of the function in it. The replica opens
those by name, because a guest may open only objects it names in its tenant's namespace.

One call runs at a time, in the main thread, so that a deadline can interrupt it.
"""

from __future__ import annotations

from contextlib import contextmanager
import os
import pickle
import signal
import sys
import time
import types
from typing import Any, Callable, Iterator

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
    _, control = Future(future, namespace=namespace, codec="bytes", data_client=data_client)
    try:
        control.result(encode_result(ok=ok, payload=payload, job_id=job_id, attempts=attempts))
    except FutureResolvedError:
        pass
    return True


def serve(fn: Callable[..., Any], queue: Queue, *, namespace: str, job_id: str, stopped: Callable[[], bool],
          data_client: DataClient | None = None) -> int:
    """Take calls from `queue` until `stopped()`; the call in hand is finished first. Returns
    how many calls were run."""
    served = 0
    while not stopped():
        try:
            msg = queue.get(timeout=_POLL_SECONDS, visibility_timeout=MAX_CALL_SECONDS)
        except RvisorError as exc:
            print(f"rvisor.replica: queue read failed: {exc}", file=sys.stderr, flush=True)
            time.sleep(_POLL_SECONDS)
            continue
        if msg is None:
            continue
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
