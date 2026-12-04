# `doc_pipeline` — Serverless Functions, Durable Workflows, Cron & Control-Plane API

End-to-end Python SDK demo exercising rvisor's serverless compute, durable workflow orchestration, scheduling, ingress, service tokens, and frontend observability APIs:

- **Function pools & revisions:** Creates a pool backed by real `rvisor-infra-data` queues, upgrades to revision 2 with `expected_revision` optimistic locking, proves `RevisionConflictError` (`409`) on stale revision writes, rolls back to revision 1, tests `admit_function`, inspects `get_function_status`, and retires drained revision 2. Pass `--python-image <id>` to also execute a live `deploy_function(...).call(...)`.
- **Durable multi-step Workflows:** Defines a 3-step DAG (`extract` → `classify` → `publish`), starts an idempotent run (`idempotency_key`), boots a real sandbox runner, claims the runner lease (`claim_workflow_runner`), executes each step inside the sandbox via `sb.exec()`, simulates a retryable failure on attempt 1 + recovery on attempt 2, checkpoints each step with real SHA-256 `output_digest`s, and completes the run.
- **Cron triggers:** Creates, updates (`*/15 * * * *` → `0 * * * *`), lists, and deletes a cron trigger targeting the function pool.
- **Ingress, service bearer tokens & `/v1/frontend/*`:** Upserts a `single_job` ingress route (`auth_mode="bearer_token"`), verifies `lookup_ingress`, issues/lists/revokes a scoped `rvst_...` service token, and reads `/v1/frontend/{sandboxes,workers,quotas}`.

## Run

```bash
source /tmp/rvisor-demo/stack.env
PYTHONPATH=python/src python3 examples/doc_pipeline/app.py

# Machine-readable JSON output
PYTHONPATH=python/src python3 examples/doc_pipeline/app.py --json
```
