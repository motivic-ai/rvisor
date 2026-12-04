"""What a deployed Workflow runner replica runs in its guest: `python -m rvisor.workflow_runner`.

A workflow runner is a Function replica (`JobKind::Function`) that serves the workflow's runner
queue. Each step inside the workflow body runs on its own deployed Function's replicas through
`workflow_step(step_key, *args, **kwargs)`.

Step outcomes are committed first-commit-wins into a durable `Dict` and appended to a durable
`Ring` journal in `rvisor-infra-data`, and mirrored onto the control-plane API run record
(`POST /v1/workflows/<name>/runs/<run_id>/runner` and `.../steps/<step_key>`). If a runner dies
before acknowledging a run item, another runner replica claims the next attempt and replays
already-committed steps from the durable `Dict` without re-executing them.
"""

from __future__ import annotations

from contextvars import ContextVar
import hashlib
import json
import os
import pickle
import secrets
import signal
import sys
import time
from typing import Any, Callable, Mapping

from .admin import AdminClient
from .client import Client
from .data import ABSENT, Dict, Future, Queue, Ring
from .data_client import DataClient
from .deploy import DeployedCall, DeployedFunction, FunctionCallError, FunctionDeadlineError
from .errors import ApiError, FutureResolvedError, RvisorError
from .replica import (
    MAX_CALL_SECONDS,
    SOURCE_KEY,
    _DeadlinePassed,
    _alarm,
    encode_call,
    load_entry,
    replica_job_id,
)
from .workflows import WorkflowRunRecordStatus, WorkflowStepStatus, validate_step_key

def _claim_runner(api_client: Any, *args: Any, **kwargs: Any) -> Any:
    if hasattr(api_client, "claim_workflow_runner"):
        return api_client.claim_workflow_runner(*args, **kwargs)
    return AdminClient.claim_workflow_runner(api_client, *args, **kwargs)


def _record_step(api_client: Any, *args: Any, **kwargs: Any) -> Any:
    if hasattr(api_client, "record_workflow_step"):
        return api_client.record_workflow_step(*args, **kwargs)
    return AdminClient.record_workflow_step(api_client, *args, **kwargs)


ENV_WORKFLOW_NAME = "RVISOR_WORKFLOW_NAME"
ENV_WORKFLOW_NAMESPACE = "RVISOR_WORKFLOW_NAMESPACE"
ENV_WORKFLOW_QUEUE = "RVISOR_WORKFLOW_QUEUE"
ENV_WORKFLOW_SOURCE = "RVISOR_WORKFLOW_SOURCE"
ENV_WORKFLOW_ENTRY = "RVISOR_WORKFLOW_ENTRY"
ENV_WORKFLOW_STEPS = "RVISOR_WORKFLOW_STEPS"
ENV_WORKFLOW_TENANT_ID = "RVISOR_WORKFLOW_TENANT_ID"
ENV_WORKFLOW_MAX_RETRIES = "RVISOR_WORKFLOW_MAX_RETRIES"

_POLL_SECONDS = 1.0
_DEFAULT_STEP_DEADLINE = 60.0
_MAX_ERROR_UTF8_BYTES = 1024


def _truncate_utf8(text: str, max_bytes: int = _MAX_ERROR_UTF8_BYTES) -> str:
    raw = text.encode("utf-8", "replace")
    if len(raw) <= max_bytes:
        return raw.decode("utf-8")
    return raw[:max_bytes].decode("utf-8", "ignore")


def run_steps_dict_name(workflow_name: str, run_id: str) -> str:
    return f"wf/{workflow_name}/steps/{run_id}"


def run_journal_ring_name(workflow_name: str, run_id: str) -> str:
    return f"wf/{workflow_name}/journal/{run_id}"


def run_output_dict_name(workflow_name: str) -> str:
    return f"wf/{workflow_name}/outputs"


def run_output_future_name(workflow_name: str, run_id: str) -> str:
    return f"wf/{workflow_name}/out/{run_id}"


def encode_run_item(*, run_id: str, args: bytes, deadline_unix_ms: int) -> bytes:
    """Queue item dispatched to a workflow's runner Function."""
    return pickle.dumps(
        {
            "run_id": run_id,
            "args": args,
            "deadline_unix_ms": int(deadline_unix_ms),
        },
        protocol=pickle.HIGHEST_PROTOCOL,
    )


def decode_run_item(raw: bytes) -> dict[str, Any]:
    item = pickle.loads(raw)
    if not isinstance(item, dict) or not {"run_id", "args", "deadline_unix_ms"} <= set(item):
        raise ValueError("not a deployed Workflow run item")
    return item


def encode_run_output(
    *,
    ok: bool,
    payload: bytes,
    output_digest: str | None,
    runner_job_id: str,
    runner_attempt: int,
) -> bytes:
    """Durable run output written to the outputs Dict and resolved on the run Future."""
    return pickle.dumps(
        {
            "ok": bool(ok),
            "payload": payload,
            "output_digest": output_digest,
            "runner_job_id": runner_job_id,
            "runner_attempt": int(runner_attempt),
        },
        protocol=pickle.HIGHEST_PROTOCOL,
    )


def decode_run_output(raw: bytes) -> dict[str, Any]:
    doc = pickle.loads(raw)
    required = {"ok", "payload", "output_digest", "runner_job_id", "runner_attempt"}
    if not isinstance(doc, dict) or not required <= set(doc):
        raise ValueError("not a deployed Workflow run output")
    return doc


class _DeployedWorkflowContext:
    def __init__(
        self,
        *,
        workflow_name: str,
        run_id: str,
        steps_map: Mapping[str, Any],
        namespace: str,
        tenant_id: int | None,
        default_max_retries: int,
        deadline_monotonic: float,
        api_client: Client,
        data_client: DataClient,
    ) -> None:
        self.workflow_name = workflow_name
        self.run_id = run_id
        self.steps_map = dict(steps_map)
        self.namespace = namespace
        self.tenant_id = tenant_id
        self.default_max_retries = default_max_retries
        self.deadline_monotonic = deadline_monotonic
        self.api_client = api_client
        self.data_client = data_client
        self.steps_dict = Dict(
            run_steps_dict_name(workflow_name, run_id),
            namespace=namespace,
            codec="bytes",
            data_client=data_client,
        )
        self.journal_ring = Ring(
            run_journal_ring_name(workflow_name, run_id),
            namespace=namespace,
            codec="bytes",
            data_client=data_client,
        )
        self.last_committed: tuple[str, int, str, str] | None = None
        self.last_failed: tuple[str, int, str, str, BaseException] | None = None

    def _scope(self) -> dict[str, Any]:
        return {} if self.tenant_id is None else {"tenant_id": self.tenant_id}

    def _mirror_committed_step(
        self, key: str, attempt: int, output_digest: str, step_job_id: str
    ) -> None:
        try:
            _record_step(self.api_client,
                self.workflow_name,
                self.run_id,
                key,
                status=WorkflowStepStatus.SUCCEEDED,
                attempt=attempt,
                output_digest=output_digest,
                job_id=step_job_id or None,
                **self._scope(),
            )
        except ApiError as api_err:
            if api_err.code not in ("run_terminal", "stale_step_attempt"):
                raise

    def _append_journal(self, event: dict[str, Any]) -> None:
        self.journal_ring.append(json.dumps(event, separators=(",", ":")).encode("utf-8"))

    def _invoke_step(
        self,
        step_fn: DeployedFunction,
        step_queue_name: str | None,
        args: tuple[Any, ...],
        kwargs: dict[str, Any],
        deadline_s: float,
    ) -> Any:
        if not step_queue_name:
            return step_fn.call(*args, _deadline=deadline_s, **kwargs)
        # Admit through the API so scale-from-zero starts a step replica if needed, then open
        # the step queue by name in this tenant's namespace (guests may access only objects they
        # opened by name in their tenant namespace).
        deadline = time.monotonic() + deadline_s
        admitted_qid = step_fn._queue_object_id(deadline)
        step_queue = Queue(
            step_queue_name,
            namespace=self.namespace,
            codec="bytes",
            data_client=self.data_client,
        )
        if admitted_qid != step_queue.object_id:
            raise RvisorError(
                f"step `{step_fn.name}` queue changed (admitted {admitted_qid} != {step_queue.object_id}); redeploy workflow"
            )
        call_id = secrets.token_hex(8)
        future_name = f"fn/{step_fn.name}/call/{call_id}"
        handle = Future(
            future_name,
            namespace=self.namespace,
            codec="bytes",
            data_client=self.data_client,
        )
        step_queue.put(
            encode_call(
                call_id=call_id,
                future=future_name,
                args=pickle.dumps((args, kwargs), protocol=pickle.HIGHEST_PROTOCOL),
                deadline_unix_ms=int((time.time() + deadline_s) * 1000),
            )
        )
        return DeployedCall(step_fn.name, call_id, handle, deadline, self.data_client).result()

    def run_step(
        self,
        step_key: str,
        *args: Any,
        max_retries: int | None = None,
        _deadline: float = _DEFAULT_STEP_DEADLINE,
        **kwargs: Any,
    ) -> Any:
        key = validate_step_key(step_key)
        entry = self.steps_map.get(key)
        if entry is None:
            raise KeyError(f"workflow `{self.workflow_name}` has no deployed step `{key}`")
        if isinstance(entry, Mapping):
            fn_name = str(entry["function"])
            step_queue_name = str(entry["queue"]) if entry.get("queue") else None
        else:
            fn_name = str(entry)
            step_queue_name = None

        # Replay path: if this step is already durably committed, mirror to the API (in case a
        # previous runner crashed between Dict CAS and record_workflow_step) and return the value
        # without invoking the step Function replica again.
        existing_raw = self.steps_dict.get(key)
        if existing_raw is not None:
            existing = pickle.loads(bytes(existing_raw))
            ex_attempt = int(existing["attempt"])
            ex_digest = str(existing["output_digest"])
            ex_job = str(existing["job_id"])
            self._mirror_committed_step(key, ex_attempt, ex_digest, ex_job)
            self.last_failed = None
            self.last_committed = (key, ex_attempt, ex_digest, ex_job)
            return pickle.loads(bytes(existing["value_bytes"]))

        retries = self.default_max_retries if max_retries is None else int(max_retries)
        if retries < 0:
            raise ValueError("`max_retries` must be >= 0")

        step_fn = DeployedFunction(
            fn_name,
            tenant_id=self.tenant_id,
            client=self.api_client,
            data_client=self.data_client,
        )

        last_exc: Exception | None = None
        for attempt in range(1, retries + 2):
            remaining = self.deadline_monotonic - time.monotonic()
            if remaining <= 0:
                raise _DeadlinePassed
            call_deadline = min(_deadline, remaining, MAX_CALL_SECONDS)
            try:
                call_res = self._invoke_step(step_fn, step_queue_name, args, kwargs, call_deadline)
            except (FunctionCallError, FunctionDeadlineError) as exc:
                if isinstance(exc, FunctionDeadlineError):
                    step_fn._admission = None
                last_exc = exc
                err_text = _truncate_utf8(str(exc))
                exc_job_id = getattr(exc, "job_id", "") or ""
                now_ms = int(time.time() * 1000)
                self._append_journal(
                    {
                        "run_id": self.run_id,
                        "step_key": key,
                        "attempt": attempt,
                        "status": WorkflowStepStatus.FAILED.value,
                        "job_id": exc_job_id,
                        "error": err_text,
                        "ts_unix_ms": now_ms,
                    }
                )
                self.last_failed = (key, attempt, err_text, exc_job_id, exc)
                try:
                    _record_step(self.api_client,
                        self.workflow_name,
                        self.run_id,
                        key,
                        status=WorkflowStepStatus.FAILED,
                        attempt=attempt,
                        error=err_text,
                        job_id=exc_job_id or None,
                        **self._scope(),
                    )
                except ApiError as api_err:
                    if api_err.code not in ("run_terminal", "stale_step_attempt"):
                        raise
                continue

            val_bytes = pickle.dumps(call_res.value, protocol=pickle.HIGHEST_PROTOCOL)
            digest = hashlib.sha256(val_bytes).hexdigest()
            committed_bytes = pickle.dumps(
                {
                    "value_bytes": val_bytes,
                    "output_digest": digest,
                    "attempt": attempt,
                    "job_id": call_res.job_id,
                },
                protocol=pickle.HIGHEST_PROTOCOL,
            )
            # First commit wins: if another runner committed this step first, mirror the winner
            # to the API and return its value.
            cas_res = self.steps_dict.cas(key, expected=ABSENT, new_value=committed_bytes)
            if not cas_res.swapped:
                winner_raw = self.steps_dict.get(key)
                if winner_raw is not None:
                    winner = pickle.loads(bytes(winner_raw))
                    win_attempt = int(winner["attempt"])
                    win_digest = str(winner["output_digest"])
                    win_job = str(winner["job_id"])
                    self._mirror_committed_step(key, win_attempt, win_digest, win_job)
                    self.last_failed = None
                    self.last_committed = (key, win_attempt, win_digest, win_job)
                    return pickle.loads(bytes(winner["value_bytes"]))

            now_ms = int(time.time() * 1000)
            self._append_journal(
                {
                    "run_id": self.run_id,
                    "step_key": key,
                    "attempt": attempt,
                    "status": WorkflowStepStatus.SUCCEEDED.value,
                    "job_id": call_res.job_id,
                    "output_digest": digest,
                    "ts_unix_ms": now_ms,
                }
            )
            self._mirror_committed_step(key, attempt, digest, call_res.job_id)
            self.last_failed = None
            self.last_committed = (key, attempt, digest, call_res.job_id)
            return call_res.value

        assert last_exc is not None
        raise last_exc


_ACTIVE_CONTEXT: ContextVar[_DeployedWorkflowContext | None] = ContextVar(
    "rvisor_deployed_workflow_context", default=None
)


def current_workflow_run_id() -> str:
    """Return the active deployed workflow `run_id` inside a workflow runner body."""
    ctx = _ACTIVE_CONTEXT.get()
    if ctx is None:
        raise RuntimeError("current_workflow_run_id() called outside a deployed workflow run")
    return ctx.run_id


def workflow_step(
    step_key: str,
    *args: Any,
    max_retries: int | None = None,
    _deadline: float = _DEFAULT_STEP_DEADLINE,
    **kwargs: Any,
) -> Any:
    """Execute a named step of the active deployed workflow on its deployed Function's replicas.

    If `step_key` was already committed in the run's durable journal, returns the committed
    value without invoking the step Function again.
    """
    ctx = _ACTIVE_CONTEXT.get()
    if ctx is None:
        raise RuntimeError("workflow_step() called outside a deployed workflow run")
    return ctx.run_step(step_key, *args, max_retries=max_retries, _deadline=_deadline, **kwargs)


def _resolve_output_future(
    workflow_name: str,
    run_id: str,
    encoded: bytes,
    *,
    namespace: str,
    data_client: DataClient,
) -> None:
    control = Future(
        run_output_future_name(workflow_name, run_id),
        namespace=namespace,
        codec="bytes",
        data_client=data_client,
    )
    try:
        control.result(encoded)
    except FutureResolvedError:
        pass


def run_workflow_item(
    fn: Callable[..., Any],
    raw: bytes,
    *,
    workflow_name: str,
    steps_map: Mapping[str, Any],
    attempts: int,
    namespace: str,
    job_id: str,
    tenant_id: int | None,
    default_max_retries: int,
    api_client: Client,
    data_client: DataClient,
) -> bool:
    """Claim and execute one queued workflow run item. Returns True if a run item was handled."""
    try:
        item = decode_run_item(raw)
        run_id = str(item["run_id"])
        args_bytes = bytes(item["args"])
        deadline_ms = int(item["deadline_unix_ms"])
    except Exception:  # noqa: BLE001 - ignore malformed queue items
        return False

    scope: dict[str, Any] = {} if tenant_id is None else {"tenant_id": tenant_id}
    outputs_dict = Dict(
        run_output_dict_name(workflow_name),
        namespace=namespace,
        codec="bytes",
        data_client=data_client,
    )
    if job_id:
        try:
            _claim_runner(api_client,
                workflow_name,
                run_id,
                job_id=job_id,
                attempt=attempts,
                **scope,
            )
        except ApiError as exc:
            if exc.code == "run_terminal":
                # Repair the output Future in case a prior runner died between complete_run
                # and Future resolution (outputs_dict is written before complete_run).
                try:
                    existing_out = outputs_dict.get(run_id)
                    if existing_out is not None:
                        _resolve_output_future(
                            workflow_name,
                            run_id,
                            bytes(existing_out),
                            namespace=namespace,
                            data_client=data_client,
                        )
                except RvisorError:
                    pass
                return True
            if exc.code in ("runner_conflict", "stale_runner_attempt"):
                return True
            raise

    remaining = deadline_ms / 1000.0 - time.time()
    ctx = _DeployedWorkflowContext(
        workflow_name=workflow_name,
        run_id=run_id,
        steps_map=steps_map,
        namespace=namespace,
        tenant_id=tenant_id,
        default_max_retries=default_max_retries,
        deadline_monotonic=time.monotonic() + max(remaining, 0.0),
        api_client=api_client,
        data_client=data_client,
    )
    caught_exc: BaseException | None = None
    if remaining <= 0:
        ok = False
        payload = b"TimeoutError: workflow run deadline exceeded"
        digest = None
    else:
        token = _ACTIVE_CONTEXT.set(ctx)
        try:
            with _alarm(remaining):
                args, kwargs = pickle.loads(args_bytes)
                value = fn(*args, **kwargs)
            out_bytes = pickle.dumps(value, protocol=pickle.HIGHEST_PROTOCOL)
            out_digest = hashlib.sha256(out_bytes).hexdigest()
            ok, payload, digest = True, out_bytes, out_digest
        except _DeadlinePassed:
            ok = False
            payload = b"TimeoutError: workflow run deadline exceeded"
            digest = None
        except Exception as exc:  # noqa: BLE001 - mark run failed and surface error to readers
            caught_exc = exc
            ok = False
            payload = f"{type(exc).__name__}: {exc}".encode("utf-8", "replace")
            digest = None
        finally:
            _ACTIVE_CONTEXT.reset(token)

    # Persist the durable output BEFORE marking the API run terminal so a crash between
    # complete_run and Future resolution can still be repaired on redelivery or read from
    # outputs_dict. Then mark the API run terminal BEFORE resolving the output Future so any
    # reader woken by the Future immediately observes the terminal run record.
    encoded = encode_run_output(
        ok=ok,
        payload=payload,
        output_digest=digest,
        runner_job_id=job_id,
        runner_attempt=attempts,
    )
    outputs_dict.put(run_id, encoded)

    try:
        if ok:
            if ctx.last_committed is not None:
                step_key, step_attempt, step_digest, step_job = ctx.last_committed
                _record_step(api_client,
                    workflow_name,
                    run_id,
                    step_key,
                    status=WorkflowStepStatus.SUCCEEDED,
                    attempt=step_attempt,
                    output_digest=step_digest,
                    job_id=step_job or None,
                    complete_run=WorkflowRunRecordStatus.SUCCEEDED,
                    **scope,
                )
            else:
                _record_step(api_client,
                    workflow_name,
                    run_id,
                    "__run__",
                    status=WorkflowStepStatus.SUCCEEDED,
                    attempt=1,
                    output_digest=digest,
                    job_id=job_id or None,
                    complete_run=WorkflowRunRecordStatus.SUCCEEDED,
                    **scope,
                )
        else:
            err_text = _truncate_utf8(payload.decode("utf-8", "replace"))
            if ctx.last_failed is not None and caught_exc is ctx.last_failed[4]:
                step_key, step_attempt, step_err, step_job, _ = ctx.last_failed
                _record_step(api_client,
                    workflow_name,
                    run_id,
                    step_key,
                    status=WorkflowStepStatus.FAILED,
                    attempt=step_attempt,
                    error=step_err,
                    job_id=step_job or None,
                    complete_run=WorkflowRunRecordStatus.FAILED,
                    **scope,
                )
            else:
                _record_step(api_client,
                    workflow_name,
                    run_id,
                    "__run__",
                    status=WorkflowStepStatus.FAILED,
                    attempt=1,
                    error=err_text,
                    job_id=job_id or None,
                    complete_run=WorkflowRunRecordStatus.FAILED,
                    **scope,
                )
    except ApiError as api_err:
        if api_err.code != "run_terminal":
            raise

    _resolve_output_future(
        workflow_name,
        run_id,
        encoded,
        namespace=namespace,
        data_client=data_client,
    )
    return True


def serve(
    fn: Callable[..., Any],
    queue: Queue,
    *,
    workflow_name: str,
    steps_map: Mapping[str, Any],
    namespace: str,
    job_id: str,
    tenant_id: int | None,
    default_max_retries: int,
    stopped: Callable[[], bool],
    api_client: Client,
    data_client: DataClient,
) -> int:
    """Serve queued runs for `workflow_name` until `stopped()` returns True."""
    served = 0
    while not stopped():
        try:
            msg = queue.get(timeout=_POLL_SECONDS, visibility_timeout=MAX_CALL_SECONDS)
        except RvisorError as exc:
            print(f"rvisor.workflow_runner: queue read failed: {exc}", file=sys.stderr, flush=True)
            time.sleep(_POLL_SECONDS)
            continue
        if msg is None:
            continue
        try:
            ran = run_workflow_item(
                fn,
                msg.value,
                workflow_name=workflow_name,
                steps_map=steps_map,
                attempts=msg.attempts,
                namespace=namespace,
                job_id=job_id,
                tenant_id=tenant_id,
                default_max_retries=default_max_retries,
                api_client=api_client,
                data_client=data_client,
            )
            served += int(ran)
            msg.ack()
        except RvisorError as exc:
            print(f"rvisor.workflow_runner: run not finished: {exc}", file=sys.stderr, flush=True)
            try:
                msg.nack()
            except RvisorError:
                pass
    return served


def main() -> int:
    env = os.environ
    try:
        wf_name = env[ENV_WORKFLOW_NAME]
        namespace = env[ENV_WORKFLOW_NAMESPACE]
        queue_name = env[ENV_WORKFLOW_QUEUE]
        source_name = env[ENV_WORKFLOW_SOURCE]
        entry = env[ENV_WORKFLOW_ENTRY]
        steps_map = json.loads(env[ENV_WORKFLOW_STEPS])
    except (KeyError, json.JSONDecodeError) as exc:
        print(
            f"rvisor.workflow_runner: invalid or missing workflow runner env ({exc})",
            file=sys.stderr,
        )
        return 2

    tenant_raw = env.get(ENV_WORKFLOW_TENANT_ID, "").strip()
    tenant_id = int(tenant_raw) if tenant_raw else None
    default_max_retries = int(env.get(ENV_WORKFLOW_MAX_RETRIES, "3"))

    stop: list[bool] = []
    signal.signal(signal.SIGTERM, lambda signum, frame: stop.append(True))

    data_client = DataClient()
    api_client = AdminClient()
    try:
        source = Dict(source_name, namespace=namespace, codec="bytes", data_client=data_client).get(
            SOURCE_KEY
        )
        if source is None:
            print(f"rvisor.workflow_runner: no source in `{source_name}`", file=sys.stderr)
            return 1
        fn = load_entry(bytes(source).decode("utf-8"), entry, wf_name)
        queue = Queue(queue_name, namespace=namespace, codec="bytes", data_client=data_client)
        job_id = replica_job_id()
        print(
            f"rvisor.workflow_runner: serving workflow {wf_name} in job {job_id or '?'}",
            file=sys.stderr,
            flush=True,
        )
        served = serve(
            fn,
            queue,
            workflow_name=wf_name,
            steps_map=steps_map,
            namespace=namespace,
            job_id=job_id,
            tenant_id=tenant_id,
            default_max_retries=default_max_retries,
            stopped=lambda: bool(stop),
            api_client=api_client,
            data_client=data_client,
        )
        print(f"rvisor.workflow_runner: stopping after {served} runs", file=sys.stderr, flush=True)
        return 0
    finally:
        api_client.close()
        data_client.close()


if __name__ == "__main__":
    # Run `main` from the canonical `rvisor.workflow_runner` module so `_ACTIVE_CONTEXT` is
    # shared with user workflow bodies that call `rvisor.workflow_step` / `current_workflow_run_id`.
    from rvisor.workflow_runner import main as _canonical_main

    sys.exit(_canonical_main())
