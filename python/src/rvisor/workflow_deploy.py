"""Deploy a Python Workflow whose runner and steps run in deployed Function replicas.

`deploy_workflow` deploys each step function as its own Function pool (running
`python -m rvisor.replica`), registers or updates the control-plane Workflow definition,
and deploys the workflow's runner Function (running `python -m rvisor.workflow_runner`).

`DeployedWorkflow.start(...)` creates the run record on the API, enqueues one run item on the
runner Function's queue, and returns immediately — the submitting process may exit while the
runner and step replicas complete the run. Any fresh process can attach by `run_id` via
`DeployedWorkflow(name).get_run(run_id).wait()` to retrieve the verified output, the control-plane
run record (runner and step `job_id`s), and the durable append-only step journal.
"""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import inspect
import json
import os
import pickle
import secrets
import sys
import time
from typing import Any, Callable, Mapping

from .client import Client
from .data import Dict, Future, Queue, Ring, get_default_data_client
from .data_client import DataClient
from .deploy import DeployedFunction, _tenant_of
from .errors import NotFoundError, RvisorError, TimeoutError as RvisorTimeoutError
from .replica import (
    ENV_ENTRY,
    ENV_FUNCTION,
    ENV_NAMESPACE,
    ENV_QUEUE,
    ENV_SOURCE,
    MAX_CALL_SECONDS,
    SOURCE_KEY,
    namespace_for_tenant,
)
from .sdk import _get_default_client
from .types import FunctionPool, validate_function_name
from .workflow_runner import (
    ENV_WORKFLOW_ENTRY,
    ENV_WORKFLOW_MAX_RETRIES,
    ENV_WORKFLOW_NAME,
    ENV_WORKFLOW_NAMESPACE,
    ENV_WORKFLOW_QUEUE,
    ENV_WORKFLOW_SOURCE,
    ENV_WORKFLOW_STEPS,
    ENV_WORKFLOW_TENANT_ID,
    decode_run_output,
    encode_run_item,
    run_journal_ring_name,
    run_output_dict_name,
    run_output_future_name,
)
from .workflows import (
    WorkflowDefinition,
    WorkflowRunRecord,
    validate_run_id,
    validate_step_key,
    validate_workflow_name,
    validate_workflow_retries,
)


class WorkflowRunError(RvisorError):
    """A deployed workflow run failed."""

    def __init__(
        self,
        message: str,
        *,
        run_id: str = "",
        runner_job_id: str = "",
        runner_attempt: int = 0,
        record: WorkflowRunRecord | None = None,
    ) -> None:
        super().__init__(message)
        self.run_id = run_id
        self.runner_job_id = runner_job_id
        self.runner_attempt = runner_attempt
        self.record = record


@dataclass(frozen=True)
class DeployedWorkflowSpec:
    """Control-plane resources created or updated by :func:`deploy_workflow`."""

    workflow: WorkflowDefinition
    runner_function: FunctionPool
    step_functions: dict[str, FunctionPool]


@dataclass(frozen=True)
class DeployedWorkflowResult:
    """Verified outcome of a completed deployed workflow run."""

    run_id: str
    value: Any
    output_digest: str
    record: WorkflowRunRecord
    journal: list[dict[str, Any]]


def _step_function_name(workflow_name: str, step_key: str) -> str:
    slug = "".join(ch if ch.isalnum() else "-" for ch in step_key.lower()).strip("-")
    while "--" in slug:
        slug = slug.replace("--", "-")
    if not slug:
        raise ValueError(f"step key {step_key!r} cannot form a Function name")
    return validate_function_name(f"{workflow_name}-s-{slug}")


def deploy_workflow(
    fn: Callable[..., Any],
    *,
    steps: Mapping[str, Callable[..., Any]],
    image: str,
    name: str | None = None,
    python: str = "python3",
    env: Mapping[str, str] | None = None,
    api_url: str | None = None,
    api_key: str | None = None,
    tenant_id: int | None = None,
    max_retries: int = 3,
    runner_pool: Mapping[str, Any] | None = None,
    step_pool: Mapping[str, Any] | None = None,
    client: Client | None = None,
    data_client: DataClient | None = None,
) -> DeployedWorkflowSpec:
    """Deploy `fn` as a Workflow runner Function and each entry in `steps` as its own Function.

    Every piece of user code executes in a `JobKind::Function` replica: the runner runs
    `python -m rvisor.workflow_runner`, and each step runs `python -m rvisor.replica`.

    Note: `api_key` (or the deploying client's key) is stored in the runner Function's `env`
    so runner replicas can authenticate to the workflow API. Callers deploying with a
    broad/admin API key should pass a tenant-scoped `api_key=...` explicitly.
    """
    target = getattr(fn, "_fn", fn)
    wf_name = validate_workflow_name(name or target.__name__.replace("_", "-").lower())
    retries = validate_workflow_retries(max_retries)
    if not steps:
        raise ValueError("`steps` must map at least one step key to a callable")

    module = sys.modules[target.__module__]
    found = getattr(module, target.__name__, None)
    if getattr(found, "_fn", found) is not target:
        raise ValueError(
            f"`{target.__name__}` must be defined at the top level of its module to be deployed"
        )
    source = inspect.getsource(module).encode("utf-8")

    runner_name = validate_function_name(f"{wf_name}-runner")
    validated_steps: dict[str, tuple[str, Callable[..., Any]]] = {}
    used_fn_names: set[str] = {runner_name}
    for raw_key, step_fn in steps.items():
        key = validate_step_key(raw_key)
        fn_name = _step_function_name(wf_name, key)
        if fn_name in used_fn_names:
            raise ValueError(f"step `{key}` collides with Function name `{fn_name}`")
        used_fn_names.add(fn_name)
        validated_steps[key] = (fn_name, step_fn)

    api = _get_default_client(client=client)
    data = get_default_data_client(data_client=data_client)
    tenant = _tenant_of(api, tenant_id)
    namespace = namespace_for_tenant(tenant)
    scope: dict[str, Any] = {} if tenant_id is None else {"tenant_id": tenant_id}

    resolved_api_url = (
        api_url
        or getattr(getattr(api, "_transport", None), "base_url", None)
        or os.environ.get("RVISOR_API_URL")
    )
    if not resolved_api_url:
        raise ValueError(
            "deploy_workflow requires an HTTP API URL for the runner replica (pass `api_url=...` or configure `RVISOR_API_URL`)"
        )
    resolved_api_key = api_key if api_key is not None else getattr(api, "_api_key", None)

    step_functions: dict[str, FunctionPool] = {}
    steps_map: dict[str, dict[str, str]] = {}
    for key, (step_fn_name, step_fn) in validated_steps.items():
        step_target = getattr(step_fn, "_fn", step_fn)
        step_mod = sys.modules[step_target.__module__]
        step_found = getattr(step_mod, step_target.__name__, None)
        if getattr(step_found, "_fn", step_found) is not step_target:
            raise ValueError(
                f"`{step_target.__name__}` must be defined at the top level of its module to be deployed"
            )
        step_src = inspect.getsource(step_mod).encode("utf-8")
        step_digest = hashlib.sha256(step_src).hexdigest()[:16]
        step_source_name = f"fn/{step_fn_name}/src/{step_digest}"
        Dict(step_source_name, namespace=namespace, codec="bytes", data_client=data).put(
            SOURCE_KEY, step_src
        )
        step_queue_name = f"fn/{step_fn_name}/q/{step_digest}-{secrets.token_hex(4)}"
        step_queue = Queue(step_queue_name, namespace=namespace, codec="bytes", data_client=data)
        step_spec = dict(
            image=image,
            argv=[python, "-m", "rvisor.replica"],
            env={
                **(env or {}),
                ENV_FUNCTION: step_fn_name,
                ENV_NAMESPACE: namespace,
                ENV_QUEUE: step_queue_name,
                ENV_SOURCE: step_source_name,
                ENV_ENTRY: step_target.__name__,
            },
            queue_object_id=step_queue.object_id,
        )
        try:
            existing_step = api.get_function(step_fn_name, **scope)
            step_pool_rec = api.update_function(
                step_fn_name,
                **step_spec,
                **scope,
                expected_revision=existing_step.next_revision,
                **(step_pool or {}),
            )
        except NotFoundError:
            step_pool_rec = api.create_function(
                step_fn_name,
                **step_spec,
                **scope,
                **(step_pool or {}),
            )
        step_functions[key] = step_pool_rec
        steps_map[key] = {"function": step_fn_name, "queue": step_queue_name}

    try:
        api.get_workflow(wf_name, **scope)
        wf_def = api.patch_workflow(
            wf_name,
            entry_function=runner_name,
            steps=list(validated_steps.keys()),
            max_retries=retries,
            **scope,
        )
    except NotFoundError:
        wf_def = api.create_workflow(
            wf_name,
            entry_function=runner_name,
            steps=list(validated_steps.keys()),
            max_retries=retries,
            **scope,
        )

    digest = hashlib.sha256(source).hexdigest()[:16]
    source_name = f"wf/{wf_name}/src/{digest}"
    Dict(source_name, namespace=namespace, codec="bytes", data_client=data).put(SOURCE_KEY, source)
    queue_name = f"wf/{wf_name}/q/{digest}-{secrets.token_hex(4)}"
    queue = Queue(queue_name, namespace=namespace, codec="bytes", data_client=data)

    runner_env: dict[str, str] = {
        **(env or {}),
        "RVISOR_API_URL": str(resolved_api_url),
        ENV_WORKFLOW_NAME: wf_name,
        ENV_WORKFLOW_NAMESPACE: namespace,
        ENV_WORKFLOW_QUEUE: queue_name,
        ENV_WORKFLOW_SOURCE: source_name,
        ENV_WORKFLOW_ENTRY: target.__name__,
        ENV_WORKFLOW_STEPS: json.dumps(steps_map, separators=(",", ":")),
        ENV_WORKFLOW_MAX_RETRIES: str(retries),
    }
    if resolved_api_key:
        runner_env["RVISOR_API_KEY"] = str(resolved_api_key)
    if tenant_id is not None:
        runner_env[ENV_WORKFLOW_TENANT_ID] = str(tenant_id)

    runner_spec = dict(
        image=image,
        argv=[python, "-m", "rvisor.workflow_runner"],
        env=runner_env,
        queue_object_id=queue.object_id,
    )
    try:
        existing_runner = api.get_function(runner_name, **scope)
        runner_fn = api.update_function(
            runner_name,
            **runner_spec,
            **scope,
            expected_revision=existing_runner.next_revision,
            **(runner_pool or {}),
        )
    except NotFoundError:
        runner_fn = api.create_function(
            runner_name,
            **runner_spec,
            **scope,
            **(runner_pool or {}),
        )

    return DeployedWorkflowSpec(
        workflow=wf_def,
        runner_function=runner_fn,
        step_functions=step_functions,
    )


class DeployedWorkflowRun:
    """Handle to a deployed workflow run; attachable by `(workflow_name, run_id)` from any process."""

    def __init__(
        self,
        workflow_name: str,
        run_id: str,
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
        data_client: DataClient | None = None,
    ) -> None:
        self.workflow_name = validate_workflow_name(workflow_name)
        self.run_id = validate_run_id(run_id)
        self._tenant_id = tenant_id
        self._client = _get_default_client(client=client)
        self._data = get_default_data_client(data_client=data_client)
        self._namespace: str | None = None

    def _scope(self) -> dict[str, Any]:
        return {} if self._tenant_id is None else {"tenant_id": self._tenant_id}

    def _get_namespace(self) -> str:
        if self._namespace is None:
            self._namespace = namespace_for_tenant(_tenant_of(self._client, self._tenant_id))
        return self._namespace

    def record(self) -> WorkflowRunRecord:
        """Fetch the control-plane workflow run record (`GET /v1/workflows/<name>/runs/<id>`)."""
        return self._client.get_workflow_run(self.workflow_name, self.run_id, **self._scope())

    def journal(self) -> list[dict[str, Any]]:
        """Read all durable step-attempt events recorded in the run's append-only `Ring`."""
        ring = Ring(
            run_journal_ring_name(self.workflow_name, self.run_id),
            namespace=self._get_namespace(),
            codec="bytes",
            data_client=self._data,
        )
        events: list[dict[str, Any]] = []
        seq = 0
        while True:
            page = ring.read(from_seq=seq, max_items=128)
            if not page:
                break
            for entry in page:
                events.append(json.loads(bytes(entry.value).decode("utf-8")))
                seq = entry.seq + 1
            if len(page) < 128:
                break
        return events

    def wait(self, *, timeout: float = 120.0) -> DeployedWorkflowResult:
        """Wait for the run to complete and return its verified value, API record, and journal."""
        deadline = time.monotonic() + max(timeout, 0.0)
        namespace = self._get_namespace()
        outputs = Dict(
            run_output_dict_name(self.workflow_name),
            namespace=namespace,
            codec="bytes",
            data_client=self._data,
        )
        raw = outputs.get(self.run_id)
        if raw is None:
            handle, _ = Future(
                run_output_future_name(self.workflow_name, self.run_id),
                namespace=namespace,
                codec="bytes",
                data_client=self._data,
            )
            remaining = max(deadline - time.monotonic(), 0.0)
            try:
                raw = handle.get(timeout=remaining)
            except RvisorTimeoutError:
                raw = outputs.get(self.run_id)
                if raw is None:
                    raise RvisorTimeoutError(
                        f"workflow `{self.workflow_name}` run `{self.run_id}` did not finish within {timeout:g}s"
                    ) from None

        answer = decode_run_output(bytes(raw))
        rec = self.record()
        while not rec.status.is_terminal and time.monotonic() < deadline:
            time.sleep(0.05)
            rec = self.record()

        if not answer["ok"]:
            msg = bytes(answer["payload"]).decode("utf-8", "replace")
            raise WorkflowRunError(
                f"{self.workflow_name} ({self.run_id}): {msg}",
                run_id=self.run_id,
                runner_job_id=str(answer["runner_job_id"]),
                runner_attempt=int(answer["runner_attempt"]),
                record=rec,
            )

        payload = bytes(answer["payload"])
        expected_digest = str(answer["output_digest"] or "")
        actual_digest = hashlib.sha256(payload).hexdigest()
        if expected_digest and actual_digest != expected_digest:
            raise WorkflowRunError(
                f"{self.workflow_name} ({self.run_id}): output digest mismatch",
                run_id=self.run_id,
                runner_job_id=str(answer["runner_job_id"]),
                runner_attempt=int(answer["runner_attempt"]),
                record=rec,
            )

        return DeployedWorkflowResult(
            run_id=self.run_id,
            value=pickle.loads(payload),
            output_digest=actual_digest,
            record=rec,
            journal=self.journal(),
        )

    def get(self, *, timeout: float = 120.0) -> Any:
        return self.wait(timeout=timeout).value


class DeployedWorkflow:
    """A deployed Workflow, looked up by name: start runs from one process, read from another."""

    def __init__(
        self,
        name: str,
        *,
        tenant_id: int | None = None,
        client: Client | None = None,
        data_client: DataClient | None = None,
    ) -> None:
        self.name = validate_workflow_name(name)
        self._tenant_id = tenant_id
        self._client = _get_default_client(client=client)
        self._data = get_default_data_client(data_client=data_client)
        self._namespace: str | None = None

    def _scope(self) -> dict[str, Any]:
        return {} if self._tenant_id is None else {"tenant_id": self._tenant_id}

    def start(
        self,
        *args: Any,
        idempotency_key: str | None = None,
        _deadline: float = 120.0,
        **kwargs: Any,
    ) -> DeployedWorkflowRun:
        """Create a workflow run record and enqueue execution on the runner Function's queue.

        Returns immediately once the run item is durably queued; the submitting process may exit.
        """
        if not 0 < _deadline <= MAX_CALL_SECONDS:
            raise ValueError(f"_deadline must be in (0, {MAX_CALL_SECONDS:g}] seconds")
        encoded_args = pickle.dumps((args, kwargs), protocol=pickle.HIGHEST_PROTOCOL)
        scope = self._scope()
        wf_def = self._client.get_workflow(self.name, **scope)
        runner_fn_name = wf_def.entry_function or validate_function_name(f"{self.name}-runner")

        if self._namespace is None:
            self._namespace = namespace_for_tenant(_tenant_of(self._client, self._tenant_id))

        run_rec = self._client.start_workflow_run(
            self.name,
            idempotency_key=idempotency_key,
            **scope,
        )
        if run_rec.status.is_terminal:
            return DeployedWorkflowRun(
                self.name,
                run_rec.run_id,
                tenant_id=self._tenant_id,
                client=self._client,
                data_client=self._data,
            )

        # Ensure the output Future exists before the runner can resolve it.
        Future(
            run_output_future_name(self.name, run_rec.run_id),
            namespace=self._namespace,
            codec="bytes",
            data_client=self._data,
        )

        runner = DeployedFunction(
            runner_fn_name,
            tenant_id=self._tenant_id,
            client=self._client,
            data_client=self._data,
        )
        deadline = time.monotonic() + _deadline
        try:
            queue_object_id = runner._queue_object_id(deadline)
            self._data.queue_put(
                queue_object_id,
                [
                    encode_run_item(
                        run_id=run_rec.run_id,
                        args=encoded_args,
                        deadline_unix_ms=int((time.time() + _deadline) * 1000),
                    )
                ],
            )
        except Exception:
            if idempotency_key is None:
                try:
                    self._client.cancel_workflow_run(self.name, run_rec.run_id, **scope)
                except RvisorError:
                    pass
            raise
        return DeployedWorkflowRun(
            self.name,
            run_rec.run_id,
            tenant_id=self._tenant_id,
            client=self._client,
            data_client=self._data,
        )

    def get_run(self, run_id: str) -> DeployedWorkflowRun:
        """Attach to an existing run by `run_id` from any process."""
        return DeployedWorkflowRun(
            self.name,
            run_id,
            tenant_id=self._tenant_id,
            client=self._client,
            data_client=self._data,
        )
