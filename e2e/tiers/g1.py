"""G1 tier: health, create, spec/image digests, spot/on-demand, idempotency, terminate, App lifecycle."""

from __future__ import annotations

import os
import secrets
import sys
import time
from typing import Any, Callable

from harness import (
    CaseResult,
    _GUEST_SIGTERM_RETRY_SETTLE_S,
    _GUEST_SIGTERM_SETTLE_S,
    _SIGTERM_DEFAULT_EXIT,
    _run_case,
    rvisor,
)

def run_g1_tier(*, strict: bool, guest: rvisor.Image | None = None) -> list[CaseResult]:
    """`guest` is a seeded cold-boot image (`--worker real`); every create then boots it."""
    results: list[CaseResult] = []
    wait_ready = True if guest is not None else None

    def settle() -> None:
        if guest is not None:
            time.sleep(_GUEST_SIGTERM_SETTLE_S)

    def sigterm_exit(sb: rvisor.Sandbox, *, grace_ms: int | None = None) -> tuple[Any, ...]:
        """Settle, terminate and wait; once, retry on a fresh guest if SIGTERM beat its handler."""
        settle()
        t0 = time.perf_counter()
        term = sb.terminate(grace_ms=grace_ms)
        final = sb.wait(timeout=10.0, poll_interval=0.005)
        ms = (time.perf_counter() - t0) * 1000.0
        if guest is None or final.exit is None or final.exit.exit_code != _SIGTERM_DEFAULT_EXIT:
            return sb, term, final, ms, False
        print(
            f"[e2e] guest {sb.id} exited {_SIGTERM_DEFAULT_EXIT} (SIGTERM beat its handler); "
            "retrying once with a fresh guest",
            file=sys.stderr,
        )
        sb = rvisor.Sandbox.create(image=guest, wait_ready=True)
        time.sleep(_GUEST_SIGTERM_RETRY_SETTLE_S)
        t0 = time.perf_counter()
        term = sb.terminate(grace_ms=grace_ms)
        final = sb.wait(timeout=10.0, poll_interval=0.005)
        return sb, term, final, (time.perf_counter() - t0) * 1000.0, True

    def case_health_and_workers() -> str:
        health = rvisor.health()
        if not health.ok:
            raise AssertionError(f"expected /healthz ok, got {health!r}")
        workers = rvisor.workers()
        return f"health={health.status}, workers={len(workers)}"

    def case_create_idempotent_get_list_terminate() -> str:
        req_id = rvisor.generate_request_id()
        image = guest or rvisor.Image.ubuntu_slim()
        sb1 = rvisor.Sandbox.create(
            image=image,
            tier=rvisor.JobTier.ON_DEMAND,
            preemption_outcome=rvisor.PreemptionOutcome.MOVE,
            cpu_millis=500,
            memory_mib=256,
            request_id=req_id,
            wait_ready=wait_ready,
        )
        terminated = False
        try:
            sb2 = rvisor.Sandbox.create(
                image=image,
                request_id=req_id,
            )
            if sb1.id != sb2.id:
                raise AssertionError(f"idempotent retry returned {sb2.id} != {sb1.id}")

            fetched = rvisor.Sandbox.from_id(sb1.id)
            if fetched.id != sb1.id:
                raise AssertionError(f"GET returned {fetched.id} != {sb1.id}")

            listed_ids = {s.id for s in rvisor.Sandbox.list()}
            if sb1.id not in listed_ids:
                raise AssertionError(f"{sb1.id} missing from GET /v1/sandboxes")

            terminated = True
            sb1, term1, final, _, retried = sigterm_exit(sb1, grace_ms=5000)
            if final.exit is None:
                raise AssertionError(f"sandbox {sb1.id} exited without exit record")
            if final.exit.exit_code != 0:
                raise AssertionError(f"expected exit_code=0, got {final.exit.exit_code}")
            if final.exit.exit_count != 1:
                raise AssertionError(f"expected exit_count=1, got {final.exit.exit_count}")

            term2 = sb1.terminate()
            if term2.status != rvisor.TerminateOutcome.ALREADY_EXITED:
                raise AssertionError(f"second terminate expected already_exited, got {term2.status}")

            return (
                f"job_id={sb1.id}, terminate={term1.status.value}, exit_code=0, exit_count=1"
                + (", sigterm_retried" if retried else "")
            )
        finally:
            if not terminated:
                try:
                    sb1.terminate()
                except rvisor.RvisorError:
                    pass

    def case_cold_boot_and_spot_tier() -> str:
        img = guest or rvisor.Image.cold_boot(spec_digest="a" * 64, image_digest="b" * 64)
        with rvisor.Sandbox(
            image=img,
            tier=rvisor.JobTier.SPOT,
            preemption_outcome=rvisor.PreemptionOutcome.STOP,
            cpu_millis=250,
            memory_mib=128,
            wait_ready=wait_ready,
        ) as sb:
            settle()
            info = sb.status()
            if info.tier is not None and info.tier != rvisor.JobTier.SPOT:
                raise AssertionError(f"expected spot tier, got {info.tier}")
            if (
                info.preemption_outcome is not None
                and info.preemption_outcome != rvisor.PreemptionOutcome.STOP
            ):
                raise AssertionError(
                    f"expected preemption_outcome=stop, got {info.preemption_outcome}"
                )
            jid = sb.id
        final = sb.wait(timeout=10.0)
        if final.exit is None or final.exit.exit_count != 1:
            raise AssertionError(f"context manager cleanup did not record exact-once exit: {final}")
        return f"spot cold-boot job_id={jid} cleaned up cleanly"

    def case_missing_sandbox_404() -> str:
        try:
            rvisor.Sandbox.from_id("job-0000000000xsnjfz")
        except rvisor.NotFoundError as exc:
            if exc.status != 404:
                raise AssertionError(f"expected 404, got {exc.status}")
            return "404 NotFoundError verified"
        raise AssertionError("expected NotFoundError for a sandbox that does not exist")

    def case_app_lifecycle() -> str:
        app = rvisor.App("e2e-g1-app")
        with app.run():
            sb = rvisor.Sandbox(image=guest, wait_ready=wait_ready)
            settle()
            jid = sb.id
        final = rvisor.Sandbox.from_id(jid)
        if not final.info.is_exited:
            final.wait(timeout=10.0)
        return f"App.run() created and cleaned up {jid}"

    def case_real_guest_ready_sigterm_exit0() -> str:
        assert guest is not None
        t0 = time.perf_counter()
        sb = rvisor.Sandbox.create(image=guest, wait_ready=True)
        create_to_ready_ms = (time.perf_counter() - t0) * 1000.0
        try:
            if sb.status().state != "running":
                raise AssertionError(f"expected running after wait_ready create, got {sb.state}")
            if sb.status().is_exited:
                raise AssertionError(f"guest {sb.id} exited before SIGTERM: {sb.info}")
            sb, _, final, terminate_to_exit_ms, retried = sigterm_exit(sb)
        except BaseException:
            try:
                sb.terminate()
            except rvisor.RvisorError:
                pass
            raise
        if final.exit is None or final.exit.exit_code != 0 or final.exit.exit_count != 1:
            raise AssertionError(f"expected exit_code=0 exit_count=1, got {final.exit}")
        return (
            f"job_id={sb.id} create_to_ready_ms={create_to_ready_ms:.2f} "
            f"terminate_to_exit_ms={terminate_to_exit_ms:.2f} exit_code=0"
            + (" sigterm_retried" if retried else "")
        )

    cases: list[tuple[str, Callable[[], str | None]]] = [
        ("health_and_workers", case_health_and_workers),
        ("create_idempotent_get_list_terminate", case_create_idempotent_get_list_terminate),
        ("cold_boot_and_spot_tier", case_cold_boot_and_spot_tier),
        ("missing_sandbox_404", case_missing_sandbox_404),
        ("app_lifecycle", case_app_lifecycle),
    ]
    if guest is not None:
        cases.append(("real_guest_ready_sigterm_exit0", case_real_guest_ready_sigterm_exit0))
    for name, fn in cases:
        results.append(_run_case("g1", name, fn, strict=strict))
    return results


