"""RPC tier: binary RVRP v2 sandbox lifecycle, StreamExec, auth, and multiplexed concurrency."""

from __future__ import annotations

import os
import secrets
import threading
import time

from harness import CaseResult, _run_case, rvisor

# Sandbox state progression used to verify HTTP<->RVRP consistency without race flakes.
# Both protocols map non-terminal creation states (`pending`/`placed`) before `running`,
# `stopping` during termination, and terminal states (`exited`/`stopped`/`failed`/`terminated`)
# last. Note that RVRP collapses `JobState::Placed` into `"pending"`
# (`crates/rvisor-infra-api/src/rpc_edge.rs::to_rpc_state`) and `JobState::Exited` (including
# `ExitReason::Moved`, which HTTP labels `"stopped"`) into `"exited"`, so those share a rank.
_SANDBOX_STATE_ORDER: dict[str, int] = {
    "pending": 0,
    "placed": 0,
    "running": 1,
    "stopping": 2,
    "exited": 3,
    "stopped": 3,
    "failed": 3,
    "terminated": 3,
}

def _assert_monotonic_state_order(earlier_state: str, later_state: str, label: str) -> None:
    """Assert both sandbox states are valid and did not regress between two sequential reads."""
    earlier_key = earlier_state.lower()
    later_key = later_state.lower()
    if earlier_key not in _SANDBOX_STATE_ORDER:
        raise AssertionError(f"{label}: unknown earlier state {earlier_state!r}")
    if later_key not in _SANDBOX_STATE_ORDER:
        raise AssertionError(f"{label}: unknown later state {later_state!r}")
    if _SANDBOX_STATE_ORDER[later_key] < _SANDBOX_STATE_ORDER[earlier_key]:
        raise AssertionError(
            f"{label}: state regressed from {earlier_state!r} to {later_state!r}"
        )


def run_rpc_tier(*, strict: bool, require_rpc: bool = False) -> list[CaseResult]:
    rpc_url = os.environ.get("RVISOR_RPC_URL", "").strip()
    if not rpc_url:
        detail = "RVISOR_RPC_URL not set (server without RVRP)"
        status = "fail" if strict or require_rpc else "skip"
        return [CaseResult("rpc", "rvrp_endpoint", status, 0.0, detail)]
    api_key = os.environ.get("RVISOR_API_KEY") or None
    http_url = os.environ.get("RVISOR_API_URL", "").strip()
    clients: list[rvisor.Client] = []

    def rpc_only(key: str | None = api_key) -> rvisor.Client:
        c = rvisor.Client(rpc_url, api_key=key)
        clients.append(c)
        if c.rpc_url != rpc_url or c.base_url != rpc_url:
            raise AssertionError(f"expected an RVRP-only client for {rpc_url}, got {c.base_url}")
        return c

    def reap(c: rvisor.Client, job_id: str) -> None:
        try:
            c.terminate_sandbox(job_id)
        except rvisor.RvisorError:
            pass

    def case_ping_and_default_routing() -> str:
        c = rpc_only()
        rtt_ms = c.ping() * 1000.0
        if not c.health().ok:
            raise AssertionError("RVRP-only health (PING) failed")
        sb = rvisor.Sandbox(wait_ready=False)
        try:
            if sb._client.rpc_url != rpc_url:
                raise AssertionError(f"default client is not routed over RVRP: {sb._client.rpc_url}")
        finally:
            sb.terminate()
        return f"ping={rtt_ms:.3f}ms, default client rpc_url={rpc_url}"

    def case_lifecycle_rpc_only() -> str:
        c = rpc_only()
        req_id = rvisor.generate_request_id()
        sb = c.create_sandbox(
            request_id=req_id,
            tier=rvisor.JobTier.SPOT,
            preemption_outcome=rvisor.PreemptionOutcome.STOP,
            cpu_millis=250,
            memory_mib=128,
        )
        try:
            return lifecycle(c, sb, req_id)
        finally:
            reap(c, sb.id)

    def lifecycle(c: rvisor.Client, sb: rvisor.SandboxInfo, req_id: str) -> str:
        if c.create_sandbox(request_id=req_id).id != sb.id:
            raise AssertionError("idempotent RVRP create returned a different job_id")
        got = c.get_sandbox(sb.id)
        if got.tier != rvisor.JobTier.SPOT or got.preemption_outcome != rvisor.PreemptionOutcome.STOP:
            raise AssertionError(f"RVRP get lost tier/preemption: {got}")
        if sb.id not in {s.id for s in c.list_sandboxes()}:
            raise AssertionError(f"{sb.id} missing from RVRP ListSandboxes")
        term = c.terminate_sandbox(sb.id, grace_ms=5000)
        final = c.wait_for_exit(sb.id, timeout=10.0, poll_interval=0.01)
        if final.exit is None or final.exit.exit_code != 0 or final.exit.exit_count != 1:
            raise AssertionError(f"expected exit_code=0 exit_count=1 over RVRP, got {final.exit}")
        again = c.terminate_sandbox(sb.id)
        if again.status != rvisor.TerminateOutcome.ALREADY_EXITED:
            raise AssertionError(f"second RVRP terminate expected already_exited, got {again.status}")
        try:
            c.get_sandbox("job-0000000000xsnjfz")
        except rvisor.NotFoundError as exc:
            if exc.status != 404:
                raise AssertionError(f"expected 404 mapping, got {exc.status}") from exc
        else:
            raise AssertionError("expected NotFoundError over RVRP")
        return f"job_id={sb.id}, terminate={term.status.value}, exit_code=0, exit_count=1"

    def case_http_rvrp_consistency() -> str:
        if not http_url:
            raise rvisor.UnsupportedOperationError(501, "RVISOR_API_URL not set")
        c = rpc_only()
        h = rvisor.Client(http_url, api_key=api_key)
        clients.append(h)
        a = c.create_sandbox(tier=rvisor.JobTier.SPOT)
        b = None
        try:
            b = h.create_sandbox(tier=rvisor.JobTier.ON_DEMAND)
            ha = h.get_sandbox(a.id)
            ra = c.get_sandbox(a.id)
            if (ha.id, ha.tier) != (a.id, rvisor.JobTier.SPOT):
                raise AssertionError(f"HTTP view of RVRP-created {a.id} differs: {ha}")
            if (ra.id, ra.tier) != (a.id, rvisor.JobTier.SPOT):
                raise AssertionError(f"RVRP view of RVRP-created {a.id} differs: {ra}")
            _assert_monotonic_state_order(ha.state, ra.state, f"HTTP->RVRP view of {a.id}")

            rb = c.get_sandbox(b.id)
            hb = h.get_sandbox(b.id)
            if (rb.id, rb.tier) != (b.id, rvisor.JobTier.ON_DEMAND):
                raise AssertionError(f"RVRP view of HTTP-created {b.id} differs: {rb}")
            if (hb.id, hb.tier) != (b.id, rvisor.JobTier.ON_DEMAND):
                raise AssertionError(f"HTTP view of HTTP-created {b.id} differs: {hb}")
            _assert_monotonic_state_order(rb.state, hb.state, f"RVRP->HTTP view of {b.id}")

            # Verify exact steady-state equality once `a` reaches terminal `exited`.
            c.terminate_sandbox(a.id, grace_ms=5000)
            c.wait_for_exit(a.id, timeout=10.0, poll_interval=0.01)
            ha_final = h.get_sandbox(a.id)
            ra_final = c.get_sandbox(a.id)
            if (ha_final.state, ra_final.state) != ("exited", "exited"):
                raise AssertionError(
                    f"steady-state view of terminated {a.id} differs: "
                    f"HTTP={ha_final.state!r}, RVRP={ra_final.state!r}"
                )
        finally:
            reap(c, a.id)
            if b is not None:
                reap(c, b.id)
        return f"rvrp-created {a.id} visible over HTTP, http-created {b.id} visible over RVRP"

    def case_stream_exec() -> str:
        c = rpc_only()
        sb = c.create_sandbox()
        try:
            chunks = c.stream_exec(sb.id, stdin=b"e2e-rvrp", chunk_count=4, chunk_bytes=1024)
        finally:
            c.terminate_sandbox(sb.id)
        data = [ch.data for ch in chunks]
        if data != [b"x" * 1024] * 4 + [b"e2e-rvrp"] or [ch.seq for ch in chunks] != list(range(5)):
            raise AssertionError(f"unexpected StreamExec chunks: {[len(d) for d in data]}")
        return "StreamExec 4x1 KiB + stdin echo in order"

    def case_auth_boundary() -> str:
        if not api_key:
            return "open-mode server (no RVISOR_API_KEY); auth boundary not applicable"
        for key in ("rvk_wrong_key", ""):
            try:
                rpc_only(key).list_sandboxes()
            except rvisor.ApiError as exc:
                if exc.status != 401:
                    raise AssertionError(f"expected 401 for key={key!r}, got {exc.status}") from exc
            else:
                raise AssertionError(f"RVRP accepted key={key!r}")
        return "wrong and missing bearer token -> UNAUTHENTICATED (401)"

    def case_concurrent_threads() -> str:
        from concurrent.futures import ThreadPoolExecutor

        c = rpc_only()

        def cycle(_: int) -> str:
            sb = c.create_sandbox()
            try:
                c.get_sandbox(sb.id)
            finally:
                c.terminate_sandbox(sb.id)
            return sb.id

        t0 = time.perf_counter()
        with ThreadPoolExecutor(16) as pool:
            ids = list(pool.map(cycle, range(64)))
        elapsed = time.perf_counter() - t0
        if len(set(ids)) != 64:
            raise AssertionError(f"expected 64 distinct sandboxes, got {len(set(ids))}")
        return f"16 threads x 64 create+get+terminate on one RVRP connection in {elapsed * 1000:.1f} ms"

    results = []
    try:
        for name, fn in [
            ("ping_and_default_routing", case_ping_and_default_routing),
            ("lifecycle_rpc_only", case_lifecycle_rpc_only),
            ("http_rvrp_consistency", case_http_rvrp_consistency),
            ("stream_exec", case_stream_exec),
            ("auth_boundary", case_auth_boundary),
            ("concurrent_16_threads", case_concurrent_threads),
        ]:
            results.append(_run_case("rpc", name, fn, strict=strict))
    finally:
        for c in clients:
            c.close()
    return results


