"""Compute tier: control-plane compute APIs plus data-backed Function, Workflow, Cron, and ServiceSpec."""

from __future__ import annotations

import secrets

from harness import CaseResult, _run_case, _safe_api_url, _safe_data_url, rvisor
from .compute_cp import _FUNCTION_CLEANUP_TIMEOUT_SECS, run_compute_control_plane_cases


def run_compute_tier(
    *,
    strict: bool,
    spec_digest: str | None = None,
    cleanup_timeout_secs: float | None = None,
) -> list[CaseResult]:
    results: list[CaseResult] = []
    tag = secrets.token_hex(4)

    api_url = _safe_api_url()
    if not api_url:
        results.append(
            CaseResult(
                tier="compute",
                name="compute_control_plane_api_available",
                status="fail" if strict else "skip",
                duration_ms=0.0,
                detail="RVISOR_API_URL not set",
            )
        )
    else:
        results.extend(
            run_compute_control_plane_cases(
                api_url=api_url,
                tag=tag,
                strict=strict,
                spec_digest=spec_digest,
                cleanup_timeout_secs=cleanup_timeout_secs,
            )
        )

    data_url = _safe_data_url()
    if not data_url:
        msg = "RVISOR_DATA_URL not set and no runnable rvisor-infra-data binary found"
        results.append(
            CaseResult(
                tier="compute",
                name="compute_data_service_available",
                status="fail" if strict else "skip",
                duration_ms=0.0,
                detail=msg,
            )
        )
        return results

    def case_function_remote_spawn_map_and_bytes() -> str:
        app = rvisor.App(f"e2e-fn-{tag}")

        @app.function()
        def mul_add(x: int, *, add: int = 1) -> int:
            return x * 3 + add

        @rvisor.Function(serialize="bytes")
        def rev_bytes(b: bytes) -> bytes:
            return b[::-1]

        with app.run():
            if mul_add.remote(4, add=2) != 14:
                raise AssertionError("Function.remote returned unexpected value")
            c = mul_add.spawn(5, add=0)
            if c.get(timeout=5.0) != 15:
                raise AssertionError("Function.spawn returned unexpected value")
            mapped = mul_add.with_options(timeout=5.0).map([1, 2, 3, 4])
            if mapped != [4, 7, 10, 13]:
                raise AssertionError(f"Function.map mismatch: {mapped}")
            if rev_bytes.with_options(timeout=5.0).remote(b"abc123") != b"321cba":
                raise AssertionError("bytes Function.remote mismatch")
            return f"remote=14, spawn=15, map={mapped}, bytes=ok"

    def case_workflow_o1_durable_fanout_and_fork() -> str:
        app = rvisor.App(f"e2e-wf-{tag}")
        counts = {"prepare": 0, "load": 0, "transform": 0}
        flaky = {"fail_once": True}

        @app.step()
        def prepare(items: list[int]) -> list[int]:
            counts["prepare"] += 1
            return list(items)

        @app.step()
        def load(x: int) -> int:
            counts["load"] += 1
            return x * 2

        @app.step(retry_policy=rvisor.RetryPolicy(max_retries=2, initial_delay_s=0.005))
        def transform(vals: list[int]) -> int:
            counts["transform"] += 1
            if flaky["fail_once"]:
                flaky["fail_once"] = False
                raise RuntimeError("transient step error")
            return sum(vals) + 100

        @app.workflow()
        def etl(items: list[int]) -> int:
            prepared = prepare(items, key="prepare")
            handles = [load.spawn(v, key=f"load-{i}") for i, v in enumerate(prepared)]
            loaded = [h.get(timeout=5.0) for h in handles]
            return transform(loaded, key="transform")

        with app.run():
            run = etl.start([1, 2, 3], tier="batch", within=60.0)
            out = run.get(timeout=10.0)
            if out != 112:
                raise AssertionError(f"workflow output mismatch: {out}")
            st = run.status()
            if st.state != "completed" or len(st.steps) != 5 or st.tier != "batch":
                raise AssertionError(f"unexpected O(1) workflow status: {st}")
            # Fork from the deterministic sequential `prepare` prefix step (must NOT re-run `prepare`,
            # while re-running the parallel `load-*` fan-out and `transform` downstream).
            prepares_before = counts["prepare"]
            loads_before = counts["load"]
            forked = run.fork(from_step="prepare")
            fork_out = forked.get(timeout=10.0)
            if fork_out != 112 or counts["prepare"] != prepares_before or counts["load"] != loads_before + 3:
                raise AssertionError(
                    f"fork replay failed: out={fork_out}, prepare={counts['prepare']} vs {prepares_before}, "
                    f"loads={counts['load']} vs {loads_before + 3}"
                )
            return f"out={out}, steps={len(st.steps)}, fork_skipped_prefix=ok"

    def case_cron_and_service_spec() -> str:
        app = rvisor.App(f"e2e-cron-{tag}")
        cron = rvisor.Cron("*/5 * * * *", at_least_once=True, cancel_existing_run=False)

        @app.workflow(schedule=cron)
        def tick(label: str) -> str:
            return f"tick:{label}"

        @app.server(port=8080, balancing="least_in_flight", exposure="shared_proxy", auth="bearer_token")
        def svc() -> str:
            return "ok"

        with app.run():
            slot = 1_764_410_400
            r1 = tick.trigger_cron(slot, "a")
            r1_dup = tick.trigger_cron(slot, "a")
            if r1.run_id != r1_dup.run_id:
                raise AssertionError("Cron at_least_once failed to deduplicate firing slot")
            if r1.get(timeout=5.0) != "tick:a":
                raise AssertionError("Cron workflow output mismatch")
            spec_d = svc.spec.to_dict()
            if spec_d["balancing_policy"] != "least_in_flight" or spec_d["auth_mode"] != "bearer_token":
                raise AssertionError(f"unexpected ServiceSpec: {spec_d}")
            return f"cron_dedup={r1.run_id}, service_policy={spec_d['balancing_policy']}"

    for name, fn in [
        ("function_remote_spawn_map_and_bytes", case_function_remote_spawn_map_and_bytes),
        ("workflow_o1_durable_fanout_and_fork", case_workflow_o1_durable_fanout_and_fork),
        ("cron_and_service_spec", case_cron_and_service_spec),
    ]:
        results.append(_run_case("compute", name, fn, strict=strict))
    return results

