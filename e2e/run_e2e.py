#!/usr/bin/env python3
"""Unified end-to-end test suite and scoreboard for rvisor, driven via `from rvisor import rvisor`.

Runs against any live server selected by `RVISOR_API_URL` (local stack or remote
control plane), or self-tests against an ephemeral loopback simulator (`--self-test`).

Tiers:
  - `g1`:       Health, create, cold-boot spec/image digests, spot/on-demand tiers, idempotent
                retry, get, list, workers, terminate + wait (`exit_code == 0`, `exit_count == 1`),
                404 handling, context manager cleanup, and `rvisor.App()` lifecycle.
  - `rpc`:      Binary `RVRP` v2 (`rvisor-rpc`) sandbox lifecycle against `rvisor-infra-api --rpc-listen`
                via `RVISOR_RPC_URL`: `PING`, create/idempotent retry/get/list/terminate/wait over an
                RVRP-only client (no HTTP endpoint), HTTP<->RVRP consistency, `StreamExec`, bearer auth,
                and 16 threads on one multiplexed connection (clean SKIP without `RVISOR_RPC_URL`).
  - `frontend`: Read-only `/v1/frontend/*` JSON display surface (`sandboxes`, `sandbox`,
                `workers`, `quotas`) and `405 Method Not Allowed` write rejection (Issue #98 / M5).
  - `m5`:       M5 multi-tenant control plane: `/v1/aliases*`, `/v1/tenants*` (with fail-closed
                `401` + issued tenant key + `403` admin boundary checks), and `/v1/ingress/*`
                custom domain verification & routing (clean SKIP on HTTP 501 unless `--strict`).
  - `net`:      M6 ingress & networking security surface (#676, #711): ingress routes with
                `auth_mode` (`bearer_token` / `public`) & `/v1/ingress/lookup` propagation,
                service + workspace bearer token lifecycle (mint/list/redaction/revoke), custom
                domain + TLS certificate store/list/get + private-key redaction, ACME HTTP-01
                challenge publish/lookup/revocation fail-closed, and auth/tenant isolation checks.
  - `m2`:       `sb.exec(...)` and `sb.exec(..., snapshot=True)` (clean SKIP on HTTP 501 unless `--strict`).
  - `m3`:       `sb.snapshot(...)`, `rvisor.Sandbox(image=snap)`, `sb.fork()`, and `rvisor.Sandbox.resume(...)`
                (clean SKIP on HTTP 501 unless `--strict`).
  - `data`:     Binary `RVDT` v2 data primitives (`Ring`, `Queue`, `Dict`, `Counter`, `Lock`, `RLock`,
                `RWLock`, `Future`, ephemeral vs named lifetimes) via `from rvisor import rvisor`
                (clean SKIP if neither `RVISOR_DATA_URL` nor a working `rvisor-infra-data` binary is available).
  - `compute`:  Issue #210 / #212 compute primitives (`Function` remote/spawn/map/bytes, `Workflow` +
                `Step` O(1) run resolution/durable replay/retry/fan-out/fork, orthogonal `Cron`
                triggers, `batch` tier + `within`, `ServiceSpec`, and `ImageBuildRecipe`) running live
                on `rvisor-infra-data` (clean SKIP when data service is unavailable unless `--strict`).
  - `perf`:     Create + terminate latency scoreboard (`p50`/`p95`/`p99`/`req/s`) with `--save`/`--compare`
                regression tracking, plus optional 3-column (`native | runsc | rvisor`) runtime comparison
                (`--runtime-bench`) per `AGENTS.md` Benchmarks policy.
  - `fn`:       A deployed Python Function on a real stack (named only): deployed with no replica,
                then a cold call and a warm call from fresh processes answered by the same guest
                job, and a call that outlives its deadline. Needs the `ubuntu` image to hold Python
                and the SDK (`e2e/python_image.py`); clean SKIP without it unless `--strict`.
  - `wf`:       A deployed two-step Python Workflow on a real stack (named only, #1932): Process A
                deploys a runner Function and two step Functions, starts a run, prints `run_id`,
                and exits; step 2 forces one retry; Process B attaches by `run_id` and checks the
                verified output, runner/step `job_id`s, and that step 1 committed once. Needs the
                `ubuntu` image to hold Python and the SDK (`e2e/python_image.py`).
  - `remote`:   Only when named (not in `all`). Against a stack this run did not start (`--client-env`,
                the file `rvisor local up --client-env` writes, or `--api-url`, `--api-key-file`, `--spec-digest`):
                unauthenticated GET -> 401, boot the seeded fixture, SIGTERM it, read exit status,
                with create->ready, terminate->exit and GET round-trip timings in a one-line
                `remote_summary=<json>`. Guest output is not readable through the API yet.
  - `shell`:    Only when named (not in `all`). Drives `rvisor shell` on a real Unix pty against either
                `--local-stack` (sim or `--worker real --shell`) or a running stack (`--client-env` /
                `--api-url` + `--api-key-file` + `--spec-digest`): measures time to first prompt, runs a
                command (`echo` in sim, `cat /etc/os-release` in Ubuntu), verifies `exit 7` propagates,
                verifies ephemeral cleanup (no live sandbox left) and `GET /v1/sandboxes/<id>/output`,
                and emits `shell_summary=<json>`.
"""

from __future__ import annotations

import argparse
import asyncio
from dataclasses import asdict, dataclass
import http.client
import importlib.util
import json
import os
from pathlib import Path
import platform
import secrets
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable, Mapping, Sequence
from urllib.parse import urlsplit


# Allow running directly as `python3 e2e/run_e2e.py` without requiring `pip install -e python`.
_REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
_SDK_SRC = os.path.join(_REPO_ROOT, "python", "src")
if _SDK_SRC not in sys.path and os.path.isdir(_SDK_SRC):
    sys.path.insert(0, _SDK_SRC)

from rvisor import resolve_api_key, resolve_api_url, resolve_data_url, rvisor  # noqa: E402
from rvisor.deploy import deploy_function  # noqa: E402

# Monotonic binary version tag matching `rvisor_protocol::BINARY_VERSION_TAG`.
_BINARY_VERSION = "v1"


def _http_request(
    base_url: str,
    method: str,
    path: str,
    *,
    api_key: str | None = None,
    json_body: Mapping[str, Any] | None = None,
    accept: str = "application/json",
    timeout: float = 10.0,
) -> tuple[int, dict[str, str], str]:
    """Perform a single HTTP/1.1 request and return `(status, lowercased_headers, body_text)`."""
    parts = urlsplit(base_url)
    conn_cls = http.client.HTTPSConnection if parts.scheme == "https" else http.client.HTTPConnection
    conn = conn_cls(parts.hostname, parts.port, timeout=timeout)
    headers: dict[str, str] = {"Accept": accept}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    body_bytes: bytes | None = None
    if json_body is not None:
        body_bytes = json.dumps(json_body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    try:
        conn.request(method, path, body=body_bytes, headers=headers)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        hdrs = {k.lower(): v for k, v in resp.getheaders()}
        return resp.status, hdrs, raw
    finally:
        conn.close()


@dataclass
class CaseResult:
    tier: str
    name: str
    status: str  # "pass" | "fail" | "skip"
    duration_ms: float
    detail: str = ""


def _percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    idx = int(round((pct / 100.0) * (len(sorted_vals) - 1)))
    idx = max(0, min(len(sorted_vals) - 1, idx))
    return sorted_vals[idx]


def _safe_api_url() -> str:
    try:
        return resolve_api_url()
    except rvisor.ConfigurationError:
        return ""


def _safe_data_url() -> str:
    try:
        return resolve_data_url()
    except rvisor.ConfigurationError:
        return ""


def _run_case(
    tier: str,
    name: str,
    fn: Callable[[], str | None],
    *,
    strict: bool,
) -> CaseResult:
    t0 = time.perf_counter()
    try:
        note = fn() or ""
        return CaseResult(
            tier=tier,
            name=name,
            status="pass",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            detail=note,
        )
    except rvisor.UnsupportedOperationError as exc:
        elapsed = (time.perf_counter() - t0) * 1000.0
        if strict:
            return CaseResult(
                tier=tier,
                name=name,
                status="fail",
                duration_ms=elapsed,
                detail=f"strict mode failed on HTTP 501: {exc}",
            )
        return CaseResult(
            tier=tier,
            name=name,
            status="skip",
            duration_ms=elapsed,
            detail=f"not implemented on server (HTTP 501): {exc.message}",
        )
    except Exception as exc:
        return CaseResult(
            tier=tier,
            name=name,
            status="fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            detail=f"{type(exc).__name__}: {exc}",
        )


# Warden `Ready` precedes the guest's own `rt_sigaction(SIGTERM)`; terminate after this settle.
# Issue #338 tracks a guest-driven ready signal to replace both settles.
_GUEST_SIGTERM_SETTLE_S = 0.25
_GUEST_SIGTERM_RETRY_SETTLE_S = 1.0
# `128 + SIGTERM`: the guest died by the default action before installing its handler.
_SIGTERM_DEFAULT_EXIT = 143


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


# Monotonic sandbox lifecycle ordering for cross-protocol (HTTP <-> RVRP) consistency checks.
# RVRP's `edge::SandboxState` collapses `JobState::Pending | JobState::Placed` into `"pending"`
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


def run_frontend_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []

    def case_sandboxes_and_detail() -> str:
        with rvisor.Sandbox(
            tier=rvisor.JobTier.ON_DEMAND,
            cpu_millis=500,
            memory_mib=256,
        ) as sb:
            listing = rvisor.frontend.sandboxes()
            if listing.surface != "frontend_readonly_v1":
                raise AssertionError(f"unexpected surface: {listing.surface!r}")
            if listing.summary.total < 1 or listing.summary.shard_count < 1:
                raise AssertionError(f"unexpected summary: {listing.summary!r}")
            if sb.id not in {item.id for item in listing.sandboxes}:
                raise AssertionError(f"{sb.id} missing from GET /v1/frontend/sandboxes")

            detail = rvisor.frontend.sandbox(sb.id)
            if detail.surface != "frontend_readonly_v1":
                raise AssertionError(f"unexpected detail surface: {detail.surface!r}")
            if detail.sandbox.id != sb.id:
                raise AssertionError(f"detail job_id mismatch: {detail.sandbox.id} != {sb.id}")
            if detail.sandbox.tenant_id != 1:
                raise AssertionError(f"expected default tenant_id=1, got {detail.sandbox.tenant_id}")
            if detail.sandbox.cpu_millis != 500:
                raise AssertionError(f"expected cpu_millis=500, got {detail.sandbox.cpu_millis}")
            if detail.sandbox.memory_mib != 256:
                raise AssertionError(f"expected memory_mib=256, got {detail.sandbox.memory_mib}")
            return (
                f"surface={listing.surface}, total={listing.summary.total}, "
                f"shards={listing.summary.shard_count}, detail={detail.sandbox.id}"
            )

    def case_workers_and_quotas() -> str:
        w = rvisor.frontend.workers()
        if w.surface != "frontend_readonly_v1":
            raise AssertionError(f"unexpected workers surface: {w.surface!r}")
        if w.summary.total != len(w.workers):
            raise AssertionError(f"workers summary.total={w.summary.total} != len={len(w.workers)}")

        q = rvisor.frontend.quotas()
        if q.surface != "frontend_readonly_v1":
            raise AssertionError(f"unexpected quotas surface: {q.surface!r}")
        for snap in q.quotas:
            if snap.shard_count < 1:
                raise AssertionError(f"invalid shard_count in quota snapshot: {snap}")

        # Unknown tenant filter must return 404 NotFoundError.
        try:
            rvisor.frontend.quotas(tenant_id=999_999_999)
        except rvisor.NotFoundError as exc:
            if exc.status != 404:
                raise AssertionError(f"expected 404 for unknown tenant_id, got {exc.status}")
        else:
            raise AssertionError("expected NotFoundError for nonexistent tenant_id=999999999")

        mode_note = f", mode={q.quotas[0].quota_mode}" if q.quotas else ""
        return (
            f"workers={w.summary.total} (ready={w.summary.ready}), "
            f"tenants={len(q.quotas)}{mode_note}, unknown_tenant=404"
        )

    def case_readonly_405_enforced() -> str:
        with rvisor.connect() as client:
            try:
                client._request("POST", "/v1/frontend/sandboxes", json_body={})
            except rvisor.ApiError as exc:
                if exc.status != 405:
                    raise AssertionError(f"expected HTTP 405 on POST /v1/frontend/sandboxes, got {exc.status}: {exc}")
                return "POST /v1/frontend/sandboxes rejected with HTTP 405"
        raise AssertionError("expected HTTP 405 on POST /v1/frontend/sandboxes, but request succeeded")

    for name, fn in [
        ("sandboxes_and_detail", case_sandboxes_and_detail),
        ("workers_and_quotas", case_workers_and_quotas),
        ("readonly_405_enforced", case_readonly_405_enforced),
    ]:
        results.append(_run_case("frontend", name, fn, strict=strict))
    return results


def run_m5_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []
    suffix = secrets.token_hex(4)

    def case_aliases_crud() -> str:
        alias = f"e2e-alias-{suffix}"
        with rvisor.Sandbox(tier=rvisor.JobTier.ON_DEMAND) as sb:
            bound = sb.bind_alias(alias)
            if bound.alias != alias or bound.job_id != sb.id:
                raise AssertionError(f"unexpected alias binding: {bound}")
            fetched = rvisor.aliases.get(alias)
            if fetched.job_id != sb.id:
                raise AssertionError(f"get_alias mismatch: {fetched.job_id} != {sb.id}")
            listed = rvisor.aliases.list()
            if alias not in {a.alias for a in listed.aliases}:
                raise AssertionError(f"{alias} missing from GET /v1/aliases")
            deleted = rvisor.aliases.delete(alias)
            if not deleted.deleted:
                raise AssertionError(f"expected deleted=True, got {deleted}")
            try:
                rvisor.aliases.get(alias)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError(f"deleted alias {alias} still resolved")
            return f"alias={alias} -> {sb.id} (set/get/list/delete ok)"

    def case_tenants_keys_and_quotas() -> str:
        tid = 40000 + secrets.randbelow(50000)
        created = rvisor.tenants.create(tid, name=f"e2e-{tid}", issue_key=True)
        if created.tenant_id != tid or not created.api_key:
            raise AssertionError(f"unexpected created tenant: {created}")
        if tid not in {t.tenant_id for t in rvisor.tenants.list()}:
            raise AssertionError(f"tenant {tid} missing from GET /v1/tenants")
        issued = rvisor.tenants.issue_key(tid, label="e2e")
        if not issued.api_key or issued.label != "e2e":
            raise AssertionError(f"unexpected issued key: {issued}")
        keys = rvisor.tenants.keys(tid)
        if len(keys) < 2:
            raise AssertionError(f"expected >= 2 keys for tenant {tid}, got {len(keys)}")
        detail = rvisor.tenants.get(tid)
        if len(detail.keys) < 2:
            raise AssertionError(f"tenant detail keys mismatch: {detail.keys}")
        quotas = rvisor.tenants.quotas(tid)
        if quotas.tenant_id != tid or quotas.shard_count < 1:
            raise AssertionError(f"unexpected tenant quotas: {quotas}")
        auth_note = ""
        if os.environ.get("RVISOR_API_KEY"):
            api_url = resolve_api_url()
            # Unauthenticated caller must fail-closed with HTTP 401 on /v1/aliases.
            with rvisor.connect(api_url, api_key="") as unauth:
                try:
                    unauth.list_aliases()
                except rvisor.ApiError as exc:
                    if exc.status != 401:
                        raise AssertionError(f"expected HTTP 401 without key, got {exc.status}")
                else:
                    raise AssertionError("expected HTTP 401 without key on /v1/aliases")
            # Issued tenant API key can query its own quotas & aliases, but cannot create tenants (403).
            with rvisor.connect(api_url, api_key=created.api_key) as tclient:
                tq = tclient.get_tenant_quotas(tid)
                if tq.tenant_id != tid:
                    raise AssertionError(f"tenant-auth quotas mismatch: {tq}")
                tclient.list_aliases()
                try:
                    tclient.create_tenant(tid + 1, name="forbidden")
                except rvisor.ApiError as exc:
                    if exc.status != 403:
                        raise AssertionError(f"expected HTTP 403 on tenant create_tenant, got {exc.status}")
                else:
                    raise AssertionError("expected HTTP 403 when tenant key calls POST /v1/tenants")
            auth_note = ", fail_closed_401+tenant_key+403_ok"
        return f"tenant={tid} keys={len(keys)} shards={quotas.shard_count}{auth_note}"

    def case_ingress_domains_and_routes() -> str:
        host = f"e2e-{suffix}.example.com"
        with rvisor.Sandbox(tier=rvisor.JobTier.ON_DEMAND) as sb:
            dom = rvisor.ingress.register_domain(host)
            if dom.ownership_state != "pending_ownership" or not dom.txt_token:
                raise AssertionError(f"unexpected pending domain: {dom}")
            fetched_dom = rvisor.ingress.get_domain(host)
            if fetched_dom.txt_token != dom.txt_token:
                raise AssertionError("custom domain txt_token mismatch on GET")
            verified = rvisor.ingress.verify_domain(host, dom.txt_token)
            if verified.ownership_state != "verified":
                raise AssertionError(f"expected verified domain, got {verified}")
            route = rvisor.ingress.upsert_route(host, job_id=sb.id, port=8080)
            if route.job_id != sb.id or route.port != 8080:
                raise AssertionError(f"unexpected ingress route: {route}")
            lookup = rvisor.ingress.lookup(host)
            if not lookup.routable or lookup.job_id != sb.id or lookup.port != 8080:
                raise AssertionError(f"unexpected ingress lookup: {lookup}")
            deleted = rvisor.ingress.delete_route(host)
            if not deleted.deleted:
                raise AssertionError(f"expected deleted=True for route, got {deleted}")
            revoked = rvisor.ingress.revoke_domain(host)
            if revoked.ownership_state != "revoked":
                raise AssertionError(f"expected revoked domain, got {revoked}")
            return f"host={host} -> {sb.id}:8080 (register/verify/route/lookup/delete/revoke ok)"

    for name, fn in [
        ("aliases_crud", case_aliases_crud),
        ("tenants_keys_and_quotas", case_tenants_keys_and_quotas),
        ("ingress_domains_and_routes", case_ingress_domains_and_routes),
    ]:
        results.append(_run_case("m5", name, fn, strict=strict))
    return results


def run_net_tier(*, strict: bool) -> list[CaseResult]:
    """M6 ingress auth_mode, service bearer tokens, TLS certs, ACME HTTP-01, and tenant isolation."""
    results: list[CaseResult] = []
    suffix = secrets.token_hex(4)

    def _upsert_replica_pool_route(
        client: rvisor.Client,
        hostname: str,
        service_id: str,
        *,
        auth_mode: str,
        tenant_id: int = 1,
    ) -> rvisor.IngressRouteRecord:
        payload: dict[str, Any] = {
            "hostname": hostname,
            "tenant_id": tenant_id,
            "exposure_mode": "shared_proxy",
            "target": {
                "kind": "replica_pool",
                "service_id": service_id,
                "tenant_id": tenant_id,
                "network_id": tenant_id,
                "replicas": [],
                "auth_mode": auth_mode,
            },
        }
        resp = client._request("POST", "/v1/ingress/routes", json_body=payload)
        parsed = client._try_parse_json(resp)
        if not isinstance(parsed, dict):
            raise AssertionError("expected JSON object from POST /v1/ingress/routes")
        return rvisor.IngressRouteRecord.from_dict(parsed)

    def case_ingress_route_auth_mode_and_lookup() -> str:
        pool_host = f"net-svc-{suffix}.apps.rvisor.local"
        job_host = f"net-job-{suffix}.apps.rvisor.local"
        svc_id = f"e2e-svc-{suffix}"
        created_hosts: list[str] = []
        with rvisor.connect() as client:
            try:
                # 1. Replica-pool route: auth_mode propagates through /v1/ingress/lookup.
                route = _upsert_replica_pool_route(
                    client, pool_host, svc_id, auth_mode=rvisor.ServiceAuthMode.BEARER_TOKEN.value
                )
                created_hosts.append(pool_host)
                if route.auth_mode != rvisor.ServiceAuthMode.BEARER_TOKEN:
                    raise AssertionError(f"expected bearer_token on route, got {route.auth_mode!r}")
                if route.service_id != svc_id:
                    raise AssertionError(f"expected service_id={svc_id!r}, got {route.service_id!r}")

                lookup = rvisor.ingress.lookup(pool_host)
                if not lookup.routable:
                    raise AssertionError(f"expected routable lookup for {pool_host}: {lookup}")
                if lookup.auth_mode != rvisor.ServiceAuthMode.BEARER_TOKEN:
                    raise AssertionError(f"expected bearer_token on lookup, got {lookup.auth_mode!r}")
                if lookup.service_id != svc_id:
                    raise AssertionError(f"expected lookup service_id={svc_id!r}, got {lookup.service_id!r}")

                # Toggle auth_mode -> public -> bearer_token and verify lookup tracks both transitions.
                route_pub = _upsert_replica_pool_route(
                    client, pool_host, svc_id, auth_mode=rvisor.ServiceAuthMode.PUBLIC.value
                )
                if route_pub.auth_mode != rvisor.ServiceAuthMode.PUBLIC:
                    raise AssertionError(f"expected public on updated route, got {route_pub.auth_mode!r}")
                lookup_pub = rvisor.ingress.lookup(pool_host)
                if lookup_pub.auth_mode != rvisor.ServiceAuthMode.PUBLIC:
                    raise AssertionError(f"expected public on lookup, got {lookup_pub.auth_mode!r}")

                _upsert_replica_pool_route(
                    client, pool_host, svc_id, auth_mode=rvisor.ServiceAuthMode.BEARER_TOKEN.value
                )
                lookup_back = rvisor.ingress.lookup(pool_host)
                if lookup_back.auth_mode != rvisor.ServiceAuthMode.BEARER_TOKEN:
                    raise AssertionError(
                        f"expected bearer_token after toggle back, got {lookup_back.auth_mode!r}"
                    )

                # 2. Single-job route via SDK helper with auth_mode toggled.
                with rvisor.Sandbox(tier=rvisor.JobTier.ON_DEMAND) as sb:
                    jroute = rvisor.ingress.upsert_route(
                        job_host,
                        job_id=sb.id,
                        port=8080,
                        auth_mode=rvisor.ServiceAuthMode.BEARER_TOKEN,
                    )
                    created_hosts.append(job_host)
                    if jroute.auth_mode != rvisor.ServiceAuthMode.BEARER_TOKEN:
                        raise AssertionError(
                            f"expected bearer_token on single_job route, got {jroute.auth_mode!r}"
                        )
                    jroute_pub = rvisor.ingress.upsert_route(
                        job_host,
                        job_id=sb.id,
                        port=8080,
                        auth_mode=rvisor.ServiceAuthMode.PUBLIC,
                    )
                    if jroute_pub.auth_mode != rvisor.ServiceAuthMode.PUBLIC:
                        raise AssertionError(
                            f"expected public on single_job route, got {jroute_pub.auth_mode!r}"
                        )
                    jlookup = rvisor.ingress.lookup(job_host)
                    if not jlookup.routable or jlookup.job_id != sb.id:
                        raise AssertionError(f"unexpected single_job lookup: {jlookup}")

                return (
                    f"pool={pool_host} (svc={svc_id}, bearer_token<->public lookup ok), "
                    f"single_job={job_host} ok"
                )
            finally:
                for host in created_hosts:
                    try:
                        rvisor.ingress.delete_route(host)
                    except rvisor.RvisorError:
                        pass

    def case_service_bearer_tokens_lifecycle() -> str:
        svc_id = f"e2e-tok-svc-{suffix}"
        pool_host = f"net-tok-{suffix}.apps.rvisor.local"
        route_created = False
        try:
            # 1. Workspace-scoped bearer token lifecycle (admin passes tenant_id=1).
            ws_issued = rvisor.tokens.issue_workspace_service_token(
                label=f"e2e-ws-{suffix}", tenant_id=1
            )
            if not ws_issued.token or not ws_issued.token_id or ws_issued.scope != "workspace":
                raise AssertionError(f"unexpected issued workspace token: {ws_issued}")
            if ws_issued.token in repr(ws_issued):
                raise AssertionError("IssuedServiceToken repr leaked plaintext token")

            ws_listed = rvisor.tokens.list_workspace_service_tokens(tenant_id=1)
            ws_ids = {t.token_id for t in ws_listed.tokens}
            if ws_issued.token_id not in ws_ids:
                raise AssertionError(f"{ws_issued.token_id} missing from workspace token list")
            if ws_issued.token in repr(ws_listed):
                raise AssertionError("workspace token list leaked plaintext secret")

            ws_revoked = rvisor.tokens.revoke_workspace_service_token(
                ws_issued.token_id, tenant_id=1
            )
            if not ws_revoked.revoked or ws_revoked.token_id != ws_issued.token_id:
                raise AssertionError(f"unexpected workspace token revoke response: {ws_revoked}")
            ws_after = {t.token_id for t in rvisor.tokens.list_workspace_service_tokens(tenant_id=1).tokens}
            if ws_issued.token_id in ws_after:
                raise AssertionError("revoked workspace token still listed")
            try:
                rvisor.tokens.revoke_workspace_service_token(ws_issued.token_id, tenant_id=1)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("second revoke of workspace token should return 404")

            # 2. Service-scoped bearer token lifecycle.
            # On real rvisor-infra-api, minting a service token requires a replica_pool route
            # naming that service_id. On SimServer, /v1/ingress/routes returns 501 while
            # /v1/services/<id>/tokens works directly.
            try:
                with rvisor.connect() as client:
                    _upsert_replica_pool_route(
                        client, pool_host, svc_id, auth_mode=rvisor.ServiceAuthMode.BEARER_TOKEN.value
                    )
                route_created = True
            except rvisor.UnsupportedOperationError:
                pass

            svc_issued = rvisor.tokens.issue_service_token(
                svc_id, label=f"e2e-svc-{suffix}", tenant_id=1
            )
            if (
                not svc_issued.token
                or not svc_issued.token_id
                or svc_issued.scope != "service"
                or svc_issued.service_id != svc_id
            ):
                raise AssertionError(f"unexpected issued service token: {svc_issued}")
            if svc_issued.token in repr(svc_issued):
                raise AssertionError("IssuedServiceToken repr leaked plaintext service token")

            svc_listed = rvisor.tokens.list_service_tokens(svc_id, tenant_id=1)
            if svc_issued.token_id not in {t.token_id for t in svc_listed.tokens}:
                raise AssertionError(f"{svc_issued.token_id} missing from service token list")
            if svc_issued.token in repr(svc_listed):
                raise AssertionError("service token list leaked plaintext secret")

            svc_revoked = rvisor.tokens.revoke_service_token(
                svc_id, svc_issued.token_id, tenant_id=1
            )
            if not svc_revoked.revoked or svc_revoked.token_id != svc_issued.token_id:
                raise AssertionError(f"unexpected service token revoke response: {svc_revoked}")
            svc_after = {
                t.token_id for t in rvisor.tokens.list_service_tokens(svc_id, tenant_id=1).tokens
            }
            if svc_issued.token_id in svc_after:
                raise AssertionError("revoked service token still listed")
            try:
                rvisor.tokens.revoke_service_token(svc_id, svc_issued.token_id, tenant_id=1)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("second revoke of service token should return 404")

            return (
                f"workspace_tok={ws_issued.token_id}, service_tok={svc_issued.token_id} "
                f"(svc={svc_id}, mint/list/redacted/revoke/404 ok)"
            )
        finally:
            if route_created:
                try:
                    rvisor.ingress.delete_route(pool_host)
                except rvisor.RvisorError:
                    pass

    def case_custom_domain_and_tls_certs_lifecycle() -> str:
        host = f"net-cert-{suffix}.example.com"
        cert_id = 700_000 + secrets.randbelow(200_000)
        wc_cert_id = cert_id + 1
        key_sentinel = f"E2E_SYNTHETIC_KEY_SENTINEL_{suffix}"
        cert_pem = f"-----BEGIN CERTIFICATE-----\nE2ESYNTHETICCERT{suffix}\n-----END CERTIFICATE-----\n"
        key_pem = f"-----BEGIN PRIVATE KEY-----\n{key_sentinel}\n-----END PRIVATE KEY-----\n"
        expires_ms = int(time.time() * 1000) + 86_400_000

        domain_registered = False
        try:
            try:
                dom = rvisor.ingress.register_domain(host)
                domain_registered = True
                if dom.ownership_state != "pending_ownership" or not dom.txt_token:
                    raise AssertionError(f"unexpected pending domain: {dom}")
                verified = rvisor.ingress.verify_domain(host, dom.txt_token)
                if verified.ownership_state != "verified":
                    raise AssertionError(f"expected verified domain, got {verified}")
            except rvisor.UnsupportedOperationError:
                # SimServer implements /v1/ingress/certs but returns 501 on /v1/ingress/domains.
                domain_registered = False

            meta = rvisor.ingress.store_cert(
                cert_id,
                cert_pem,
                key_pem,
                hostname=host if domain_registered else None,
                expires_at_unix_ms=expires_ms,
            )
            if meta.cert_id != cert_id or meta.is_wildcard:
                raise AssertionError(f"unexpected stored cert metadata: {meta}")
            if domain_registered and meta.hostname != host:
                raise AssertionError(f"expected cert hostname={host!r}, got {meta.hostname!r}")
            if key_sentinel in repr(meta) or key_sentinel in meta.cert_chain_pem:
                raise AssertionError("private key material leaked in store_cert response")

            listed = rvisor.ingress.list_certs()
            if cert_id not in {c.cert_id for c in listed.certificates}:
                raise AssertionError(f"cert_id={cert_id} missing from list_certs()")
            if key_sentinel in repr(listed):
                raise AssertionError("private key material leaked in list_certs response")

            got = rvisor.ingress.get_cert(cert_id)
            if got.cert_id != cert_id or got.cert_chain_pem != cert_pem:
                raise AssertionError(f"get_cert mismatch: {got}")
            if key_sentinel in repr(got):
                raise AssertionError("private key material leaked in get_cert response")

            # Verify raw wire JSON never leaks private key bytes.
            with rvisor.connect() as raw_client:
                raw_resp = raw_client._request("GET", f"/v1/ingress/certs/{cert_id}")
            raw_text = raw_resp.body.decode("utf-8", errors="replace")
            if key_sentinel in raw_text:
                raise AssertionError("private key material leaked in raw GET /v1/ingress/certs JSON")

            # Platform wildcard cert stored under tenant_id=0 and queryable via tenant_id=0.
            wc_meta = rvisor.ingress.store_cert(
                wc_cert_id,
                cert_pem,
                key_pem,
                is_wildcard=True,
                expires_at_unix_ms=expires_ms,
            )
            if wc_meta.cert_id != wc_cert_id or wc_meta.tenant_id != 0 or not wc_meta.is_wildcard:
                raise AssertionError(f"unexpected wildcard cert metadata: {wc_meta}")
            wc_got = rvisor.ingress.get_cert(wc_cert_id, tenant_id=0)
            if wc_got.cert_id != wc_cert_id or not wc_got.is_wildcard:
                raise AssertionError(f"wildcard get_cert mismatch: {wc_got}")

            # Nonexistent cert returns 404.
            try:
                rvisor.ingress.get_cert(cert_id + 99_999)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("expected 404 NotFoundError for missing cert_id")

            dom_note = f"domain={host} verified+revoked" if domain_registered else "domain_api=501(sim)"
            return f"cert_id={cert_id}, wildcard_cert_id={wc_cert_id}, {dom_note}, key_redacted=ok"
        finally:
            if domain_registered:
                try:
                    rvisor.ingress.revoke_domain(host)
                except rvisor.RvisorError:
                    pass

    def case_acme_http01_challenge_lifecycle() -> str:
        host = f"net-acme-{suffix}.example.com"
        token = f"acme-tok-{suffix}"
        key_auth = f"{token}.thumbprint-{suffix}"
        domain_registered = False
        revoked = False
        try:
            try:
                rvisor.ingress.register_domain(host)
                domain_registered = True
            except rvisor.UnsupportedOperationError:
                domain_registered = False

            ch = rvisor.ingress.set_acme_http01(host, token, key_auth)
            if ch.hostname != host or ch.token != token or ch.key_authorization != key_auth:
                raise AssertionError(f"unexpected ACME challenge from PUT: {ch}")
            if ch.directory_version < 1:
                raise AssertionError(f"expected directory_version >= 1, got {ch.directory_version}")

            fetched = rvisor.ingress.lookup_acme_http01(host, token)
            if (
                fetched.hostname != host
                or fetched.token != token
                or fetched.key_authorization != key_auth
            ):
                raise AssertionError(f"ACME challenge lookup mismatch: {fetched} != {ch}")

            try:
                rvisor.ingress.lookup_acme_http01(host, f"missing-{suffix}")
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("expected 404 NotFoundError for missing ACME challenge token")

            if domain_registered:
                rev = rvisor.ingress.revoke_domain(host)
                revoked = True
                if rev.ownership_state != "revoked":
                    raise AssertionError(f"expected revoked domain, got {rev}")
                # Revoking the domain must fail-closed ACME lookup with 404.
                try:
                    rvisor.ingress.lookup_acme_http01(host, token)
                except rvisor.NotFoundError:
                    pass
                else:
                    raise AssertionError(
                        "expected 404 NotFoundError on ACME lookup after domain revocation"
                    )
                return f"host={host} token={token} (put/get/404-missing/revoke->404 ok)"
            return f"host={host} token={token} (put/get/404-missing ok, domain_api=501)"
        finally:
            if domain_registered and not revoked:
                try:
                    rvisor.ingress.revoke_domain(host)
                except rvisor.RvisorError:
                    pass

    def case_net_auth_and_tenant_isolation() -> str:
        if not resolve_api_key():
            return "auth disabled on target stack (unauthenticated mode)"

        api_url = resolve_api_url()
        # 1. Unauthenticated callers must fail closed with HTTP 401 on certs, tokens, and ACME.
        with rvisor.connect(api_url, api_key="") as unauth:
            for label, call in [
                ("GET /v1/ingress/certs", lambda: unauth.list_certs()),
                (
                    "GET /v1/service-tokens",
                    lambda: unauth.list_workspace_service_tokens(tenant_id=1),
                ),
                (
                    "GET /v1/ingress/acme/...",
                    lambda: unauth.lookup_acme_http01(f"unauth-{suffix}.example.com", "tok"),
                ),
            ]:
                try:
                    call()
                except rvisor.ApiError as exc:
                    if exc.status != 401:
                        raise AssertionError(f"expected HTTP 401 on {label}, got {exc.status}")
                else:
                    raise AssertionError(f"expected HTTP 401 without key on {label}")

        # 2. Cross-tenant isolation and admin-only boundaries (when /v1/tenants is supported).
        tid_a = 60_000 + secrets.randbelow(15_000)
        tid_b = tid_a + 1
        try:
            ta = rvisor.tenants.create(tid_a, name=f"e2e-net-a-{suffix}", issue_key=True)
            tb = rvisor.tenants.create(tid_b, name=f"e2e-net-b-{suffix}", issue_key=True)
        except rvisor.UnsupportedOperationError:
            return "fail_closed_401_ok (tenant API 501 on sim)"

        if not ta.api_key or not tb.api_key:
            raise AssertionError("expected issued tenant API keys for isolation check")

        cid_a = 900_000 + secrets.randbelow(50_000)
        cert_pem = f"-----BEGIN CERTIFICATE-----\nTENANTA{suffix}\n-----END CERTIFICATE-----\n"
        key_pem = f"-----BEGIN PRIVATE KEY-----\nTENANTA_KEY_{suffix}\n-----END PRIVATE KEY-----\n"

        with (
            rvisor.connect(api_url, api_key=ta.api_key) as client_a,
            rvisor.connect(api_url, api_key=tb.api_key) as client_b,
        ):
            client_a.store_cert(cid_a, cert_pem, key_pem)
            if cid_a in {c.cert_id for c in client_b.list_certs().certificates}:
                raise AssertionError("tenant B saw tenant A certificate in list_certs")
            try:
                client_b.get_cert(cid_a)
            except rvisor.NotFoundError:
                pass
            else:
                raise AssertionError("tenant B fetched tenant A certificate")

            tok_a = client_a.issue_workspace_service_token(label="tenant-a")
            try:
                if tok_a.token_id in {t.token_id for t in client_b.list_workspace_service_tokens().tokens}:
                    raise AssertionError("tenant B saw tenant A workspace service token")
            finally:
                client_a.revoke_workspace_service_token(tok_a.token_id)

            # Tenant key cannot store a platform wildcard cert (admin-only -> 403).
            try:
                client_a.store_cert(cid_a + 1, cert_pem, key_pem, is_wildcard=True)
            except rvisor.ApiError as exc:
                if exc.status != 403:
                    raise AssertionError(
                        f"expected HTTP 403 on tenant wildcard cert store, got {exc.status}"
                    )
            else:
                raise AssertionError("expected HTTP 403 when tenant stores wildcard cert")

            # Tenant key cannot query ACME HTTP-01 lookup (admin/edge-only -> 403).
            try:
                client_a.lookup_acme_http01(f"iso-{suffix}.example.com", "tok")
            except rvisor.ApiError as exc:
                if exc.status != 403:
                    raise AssertionError(
                        f"expected HTTP 403 on tenant ACME lookup, got {exc.status}"
                    )
            else:
                raise AssertionError("expected HTTP 403 when tenant calls ACME lookup")

        return f"fail_closed_401_ok, tenant_isolation({tid_a}!={tid_b})_404+403_ok"

    for name, fn in [
        ("ingress_route_auth_mode_and_lookup", case_ingress_route_auth_mode_and_lookup),
        ("service_bearer_tokens_lifecycle", case_service_bearer_tokens_lifecycle),
        ("custom_domain_and_tls_certs_lifecycle", case_custom_domain_and_tls_certs_lifecycle),
        ("acme_http01_challenge_lifecycle", case_acme_http01_challenge_lifecycle),
        ("net_auth_and_tenant_isolation", case_net_auth_and_tenant_isolation),
    ]:
        results.append(_run_case("net", name, fn, strict=strict))
    return results


def run_m2_tier(*, strict: bool, ubuntu: bool = False) -> list[CaseResult]:
    results: list[CaseResult] = []

    def start() -> rvisor.Sandbox:
        if ubuntu:
            return rvisor.Sandbox(image="ubuntu", argv=["/bin/sleep", "120"], env={"BASE": "inherited"})
        return rvisor.Sandbox()

    def case_exec_basic() -> str:
        with start() as sb:
            res = sb.exec("echo", "rvisor-m2-ok", env={"E2E_ENV": "1"}, workdir="/tmp")
            if res.exit_code != 0:
                raise AssertionError(f"exec failed with exit_code={res.exit_code}: {res.stderr}")
            if "rvisor-m2-ok" not in res.stdout:
                raise AssertionError(f"unexpected stdout: {res.stdout!r}")
            return f"stdout={res.stdout.strip()!r}"

    def case_exec_with_snapshot() -> str:
        with start() as sb:
            if ubuntu:
                res = sb.exec("/bin/sh", "-c", "echo saved > /tmp/checkpoint", snapshot=True)
            else:
                res = sb.exec("echo", "snap-step", snapshot=True)
            if res.exit_code != 0:
                raise AssertionError(f"exec snapshot failed: {res}")
            if not res.snapshot_id:
                raise AssertionError("exec(..., snapshot=True) returned empty snapshot_id")
            if ubuntu:
                with rvisor.Sandbox(image=rvisor.Image.from_snapshot(res.snapshot_id), wait_ready=True) as clone:
                    restored = clone.exec("/bin/sh", "-c", 'printf "%s:" "$BASE"; cat /tmp/checkpoint', timeout=10)
                    if (restored.exit_code, restored.stdout) != (0, "inherited:saved\n"):
                        raise AssertionError(f"restored exec lost environment or checkpointed file: {restored}")
            return f"snapshot_id={res.snapshot_id}"

    def case_guest_exec() -> str:
        with start() as sb:
            result = sb.exec(
                "/bin/sh", "-c",
                'printf "%s|%s|%s" "$BASE" "$KEY" "$PWD" > marker; cat marker; echo error >&2; exit 23',
                env={"KEY": "two words"}, workdir="/tmp", timeout=10,
            )
            expected = "inherited|two words|/tmp"
            if (result.exit_code, result.stdout, result.stderr) != (23, expected, "error\n"):
                raise AssertionError(f"unexpected guest result: {result}")
            read = sb.exec("cat", "/tmp/marker", timeout=10)
            if read.exit_code != 0 or read.stdout != expected:
                raise AssertionError(f"second exec lost sandbox state: {read}")
            return f"exit=23, separate streams, shared state on {sb.id}"

    def case_exec_timeout() -> str:
        with start() as sb:
            short_timeout_ms = 300
            try:
                sb.exec("/bin/sleep", "10", timeout_ms=short_timeout_ms)
            except rvisor.ExecTimeoutError as exc:
                if not isinstance(exc, rvisor.ApiError) or not isinstance(exc, rvisor.TimeoutError):
                    raise AssertionError(f"ExecTimeoutError has wrong base classes: {type(exc).__mro__}")
                if exc.status != 408 or exc.code != "exec_timeout":
                    raise AssertionError(
                        f"unexpected ExecTimeoutError status/code: status={exc.status} code={exc.code!r}"
                    )
                if exc.timeout_ms != short_timeout_ms:
                    raise AssertionError(
                        f"expected echoed timeout_ms={short_timeout_ms}, got {exc.timeout_ms!r}"
                    )
            else:
                raise AssertionError("expected ExecTimeoutError for sleep past timeout_ms")

            followup = sb.exec("/bin/echo", "after-timeout", timeout_ms=10_000)
            if followup.exit_code != 0 or followup.stdout != "after-timeout\n":
                raise AssertionError(f"follow-up exec after timeout failed: {followup}")
            if followup.timeout_ms != 10_000:
                raise AssertionError(
                    f"expected follow-up timeout_ms=10000, got {followup.timeout_ms!r}"
                )
            return f"timed out at {short_timeout_ms}ms and follow-up exec succeeded on {sb.id}"

    if ubuntu:
        results.append(_run_case("m2", "exec_guest_process", case_guest_exec, strict=strict))
        results.append(_run_case("m2", "exec_timeout_and_recovery", case_exec_timeout, strict=strict))

    for name, fn in [
        ("exec_basic", case_exec_basic),
        ("exec_with_snapshot", case_exec_with_snapshot),
    ]:
        results.append(_run_case("m2", name, fn, strict=strict))
    return results


def run_m3_tier(
    *, strict: bool, guest: rvisor.Image | None = None, ubuntu: bool = False
) -> list[CaseResult]:
    """`ubuntu`: the stack has the Ubuntu image, whose shell lets the fork case read the guest."""
    results: list[CaseResult] = []
    wait_ready = True if guest is not None else None

    def case_snapshot_and_create_from_snapshot() -> str:
        with rvisor.Sandbox(image=guest, wait_ready=wait_ready) as sb:
            snap = sb.snapshot(mode=rvisor.SnapshotMode.FORK)
            if not snap.snapshot_id or not snap.manifest_digest:
                raise AssertionError(f"invalid snapshot: {snap}")
            if snap.captured_parts is None:
                raise AssertionError(f"snapshot missing captured_parts: {snap}")
            with rvisor.Sandbox(image=snap, wait_ready=wait_ready) as clone:
                if clone.id == sb.id:
                    raise AssertionError(f"clone returned identical job_id: {clone.id}")
                return (
                    f"snapshot={snap.snapshot_id} (parts={snap.captured_parts}) "
                    f"-> clone={clone.id}"
                )

    def case_fork_sandbox() -> str:
        def marker(sb: rvisor.Sandbox, write: str | None = None) -> str:
            script = "cat /tmp/marker" if write is None else f"printf {write} > /tmp/marker"
            res = sb.exec("/bin/sh", "-c", script, timeout=10)
            if res.exit_code != 0:
                raise AssertionError(f"marker in {sb.id}: {res}")
            return res.stdout

        if ubuntu:
            start = rvisor.Sandbox(image="ubuntu", argv=["/bin/sleep", "120"], wait_ready=True)
        else:
            start = rvisor.Sandbox(image=guest, wait_ready=wait_ready)
        with start as parent:
            if ubuntu:
                marker(parent, "before-fork")
            request_id = rvisor.generate_request_id()
            child = parent.fork(
                tier=rvisor.JobTier.SPOT, request_id=request_id, wait_ready=True if ubuntu else wait_ready
            )
            try:
                if child.id == parent.id:
                    raise AssertionError("fork returned identical job_id")
                if child.info.tier != rvisor.JobTier.SPOT:
                    raise AssertionError(f"fork asked for spot, child is {child.info.tier}")
                retried = parent.fork(tier=rvisor.JobTier.SPOT, request_id=request_id)
                if retried.id != child.id:
                    raise AssertionError(f"retried fork made {retried.id}, the first made {child.id}")
                if not ubuntu:
                    return f"parent={parent.id} -> fork={child.id} (tier and retry checked)"
                # The child starts with the parent's files, and neither sees the other's writes.
                if (seen := marker(child)) != "before-fork":
                    raise AssertionError(f"child does not have the parent's file: {seen!r}")
                marker(child, "child")
                if (seen := marker(parent)) != "before-fork":
                    raise AssertionError(f"the child's write reached the parent: {seen!r}")
                marker(parent, "parent-later")
                if (seen := marker(child)) != "child":
                    raise AssertionError(f"the parent's write reached the child: {seen!r}")
                return f"parent={parent.id} -> fork={child.id} (tier, retry, contents, isolation)"
            finally:
                child.terminate()

    def case_stop_snapshot_and_resume() -> str:
        sb = rvisor.Sandbox(image=guest, wait_ready=wait_ready)
        job_id = sb.id

        def same_job(what: str, got: str) -> None:
            if got != job_id:
                raise AssertionError(f"{what} changed job_id: {got} != {job_id}")

        try:
            snap = sb.pause()
            if not snap.snapshot_id or not snap.manifest_digest:
                raise AssertionError(f"invalid stop snapshot: {snap}")
            status = sb.status()
            same_job("status", sb.id)
            if status.state != "stopped":
                raise AssertionError(
                    f"expected state='stopped' after stop snapshot, got {status.state!r}"
                )
            if status.last_snapshot != snap.manifest_digest:
                raise AssertionError(
                    f"expected last_snapshot={snap.manifest_digest!r}, got {status.last_snapshot!r}"
                )
            if sb.resume(wait_ready=True) is not sb or sb.state == "stopped":
                raise AssertionError(f"handle failed to resume in place: {sb!r}")
            same_job("resume by handle", sb.id)
            sb.pause()
            with rvisor.Client(os.environ.get("RVISOR_RPC_URL") or None) as client:
                resumed = rvisor.Sandbox.resume(job_id, client=client, wait_ready=True)
                same_job("resume by id", resumed.id)
                if resumed.state != "running":
                    raise AssertionError(f"resumed sandbox {resumed.id} is {resumed.state}")
                return (
                    f"stopped={job_id} (last_snapshot={snap.manifest_digest[:12]}...) "
                    f"-> resumed={resumed.id} (state={resumed.state})"
                )
        finally:
            with rvisor.Client() as cleanup:
                cleanup.terminate_sandbox(job_id)

    def case_terminate_is_final() -> str:
        """A terminated job is not started again under its id, by id or by handle (#2122),
        whether or not it was snapshotted while it ran. Such a snapshot starts a new job."""
        # Ids as create returned them: a handle's own id follows whatever a later read answers.
        started: list[str] = []
        client = rvisor.Client()
        expected_over = "rvrp" if os.environ.get("RVISOR_RPC_URL", "").strip() else "http"

        def create(image: rvisor.Image | rvisor.Snapshot | None, ready: bool | None) -> rvisor.Sandbox:
            request_id = rvisor.generate_request_id()
            try:
                sb = rvisor.Sandbox(image=image, request_id=request_id, wait_ready=ready)
            except Exception as create_error:
                try:
                    started.append(rvisor.Sandbox(image=image, request_id=request_id, wait_ready=False).id)
                except Exception as recovery_error:
                    raise AssertionError(
                        f"create {request_id} failed: {create_error}; recovery failed: {recovery_error}"
                    ) from recovery_error
                raise
            started.append(sb.id)
            return sb

        def terminate(job_id: str) -> rvisor.SandboxInfo:
            try:
                client.terminate_sandbox(job_id, grace_ms=0)
                final = client.wait_for_exit(job_id, timeout=10.0)
            except Exception as exc:
                raise AssertionError(f"could not terminate {job_id}: {exc}") from exc
            if final.job_id != job_id or final.state != "exited" or final.exit is None:
                raise AssertionError(f"expected {job_id} to have exited, got {final}")
            return final

        def lifecycle(info: rvisor.SandboxInfo) -> dict[str, object]:
            return {
                "job_id": info.job_id,
                "state": info.state,
                "exit": info.exit,
                "worker_id": info.worker_id,
                "attempt": info.attempt,
                "epoch": info.epoch,
                "last_snapshot": info.last_snapshot,
            }

        def refused(sb: rvisor.Sandbox, snapshotted: bool) -> list[str]:
            job_id = sb.id
            final = terminate(job_id)
            before = lifecycle(final)
            if (final.last_snapshot is not None) != snapshotted:
                raise AssertionError(f"last_snapshot of a job snapshotted={snapshotted}: {final}")
            ways = [
                ("by id", lambda: rvisor.Sandbox.resume(job_id, wait_ready=wait_ready)),
                ("by handle", lambda: sb.resume(wait_ready=wait_ready)),
            ]
            if snapshotted:
                ways.append((
                    "with its snapshot",
                    lambda: rvisor.Sandbox.resume(
                        job_id, manifest_digest=final.last_snapshot, wait_ready=wait_ready
                    ),
                ))
            refusals = []
            for how, resume in ways:
                try:
                    resumed = resume()
                except rvisor.ApiError as exc:
                    over = "rvrp" if exc.message.startswith("rvrp:") else "http"
                    code = "failed_precondition" if expected_over == "rvrp" else "resume_conflict"
                    if (over, exc.status, exc.code) != (expected_over, 409, code):
                        raise AssertionError(
                            f"resume {how} of {job_id}: expected 409/{code} over {expected_over}, "
                            f"got {exc.status}/{exc.code} over {over}"
                        ) from exc
                    refusals.append(f"{exc.status}/{exc.code} {over}")
                else:
                    started.append(resumed.id)
                    raise AssertionError(
                        f"a terminated job (snapshotted={snapshotted}) was resumed {how}: "
                        f"asked for {job_id}, got {resumed.id} in state {resumed.state}"
                    )
                after = lifecycle(client.get_sandbox(job_id))
                for field, value in before.items():
                    if after[field] != value:
                        raise AssertionError(
                            f"refused resume {how} changed {job_id} {field}: {value!r} -> {after[field]!r}"
                        )
            if len(refusals) != (3 if snapshotted else 2):
                raise AssertionError(f"incomplete resume coverage for {job_id}: {refusals}")
            return refusals

        case_error = None
        try:
            plain = create(guest, wait_ready)
            refusals = refused(plain, snapshotted=False)

            kept = create(guest, wait_ready)
            snap = kept.snapshot(mode=rvisor.SnapshotMode.FORK)
            refusals += refused(kept, snapshotted=True)
            clone = create(snap, True)
            if clone.id in (plain.id, kept.id):
                raise AssertionError(f"a clone of a terminated job's snapshot took its id: {clone.id}")
            if clone.state != "running":
                raise AssertionError(f"expected clone {clone.id} to be running, got {clone.state}")

            # Terminating a paused sandbox ends it too: what was resumable no longer is.
            paused = create(guest, wait_ready)
            paused.pause()
            refusals += refused(paused, snapshotted=True)
            return (
                f"terminated={plain.id},{kept.id},{paused.id}: {len(refusals)} resumes refused "
                f"({', '.join(sorted(set(refusals)))}); "
                f"the snapshot of {kept.id} starts {clone.id}"
            )
        except Exception as exc:
            case_error = exc
            raise
        finally:
            errors = []
            for job_id in dict.fromkeys(started):
                try:
                    terminate(job_id)
                except Exception as exc:
                    errors.append(str(exc))
            client.close()
            if errors:
                message = "cleanup failed: " + "; ".join(errors)
                if case_error is not None:
                    message = f"{type(case_error).__name__}: {case_error}; {message}"
                raise AssertionError(message)

    def case_delete_snapshot_lifecycle() -> str:
        with rvisor.Sandbox(image=guest, wait_ready=wait_ready) as sb:
            snap = sb.snapshot(mode=rvisor.SnapshotMode.FORK)
            with rvisor.Client.from_env() as client:
                deleted = client.delete_snapshot(snap.manifest_digest)
                if not deleted.deleted or deleted.manifest_digest != snap.manifest_digest:
                    raise AssertionError(f"unexpected delete_snapshot response: {deleted}")
                try:
                    client.delete_snapshot(snap.manifest_digest)
                except rvisor.NotFoundError as exc:
                    if exc.status != 404 or exc.code != "snapshot_not_found":
                        raise AssertionError(
                            f"repeat delete_snapshot expected 404/snapshot_not_found, got {exc.status}/{exc.code}"
                        ) from exc
                else:
                    raise AssertionError("repeat delete_snapshot unexpectedly succeeded")
            return f"deleted={snap.manifest_digest[:12]}..., repeat=404(snapshot_not_found)"

    for name, fn in [
        ("snapshot_and_create_from_snapshot", case_snapshot_and_create_from_snapshot),
        ("fork_sandbox", case_fork_sandbox),
        ("stop_snapshot_and_resume", case_stop_snapshot_and_resume),
        ("terminate_is_final", case_terminate_is_final),
        ("delete_snapshot_lifecycle", case_delete_snapshot_lifecycle),
    ]:
        results.append(_run_case("m3", name, fn, strict=strict))
    return results


def _find_workspace_binary(name: str, *, prefer_release: bool = False) -> str | None:
    target_roots: list[str] = []
    env_target = os.environ.get("CARGO_TARGET_DIR", "").strip()
    if env_target:
        target_roots.append(env_target)
    target_roots.append(os.path.join(_REPO_ROOT, "target"))
    profiles = ("release", "debug") if prefer_release else ("debug", "release")
    for root in target_roots:
        for profile in profiles:
            candidate = os.path.join(root, profile, name)
            if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
                return candidate
    return shutil.which(name)


def _find_data_binary() -> str | None:
    return _find_workspace_binary("rvisor-infra-data")


class _ManagedLocalStack:
    """RAII launcher for `rvisor local up --mode <real|auto|sim>` in E2E runs."""

    def __init__(
        self,
        rvisor_bin: str,
        *,
        mode: str = "real",
        worker: str = "null",
        capacity: int = 256,
        strict_g1: bool = False,
        api_key: str | None = None,
        shell: bool = False,
        ubuntu_tarball: str | None = None,
        bind_host: str | None = None,
        egress_uplink_allow: Sequence[str] | None = None,
        startup_timeout: float = 15.0,
    ) -> None:
        self._tmpdir = tempfile.TemporaryDirectory(prefix="rvisor-e2e-stack-")
        self._proc: subprocess.Popen[bytes] | None = None
        self._log_fh: Any = None
        self._log_path = os.path.join(self._tmpdir.name, "local-stack.log")
        self.api_url: str | None = None
        self.api_key: str | None = api_key
        self.rpc_url: str | None = None
        self.data_url: str | None = None
        self.spec_digest: str | None = None
        self.image_digest: str | None = None
        self.shell_spec_digest: str | None = None
        self.ubuntu_image_id: str | None = None
        try:
            state_dir = os.path.join(self._tmpdir.name, "state")
            env_file = os.path.join(self._tmpdir.name, "stack.env")
            addr_file = os.path.join(self._tmpdir.name, "stack.addr")
            os.makedirs(state_dir, exist_ok=True)
            bin_dir = os.path.dirname(os.path.abspath(rvisor_bin))
            cmd = [
                rvisor_bin,
                "local",
                "up",
                "--mode",
                mode,
                "--worker",
                worker,
                "--port",
                "0",
                "--state-dir",
                state_dir,
                "--bin-dir",
                bin_dir,
                "--env-file",
                env_file,
                "--addr-file",
                addr_file,
                "--capacity",
                str(capacity),
                "--startup-timeout-ms",
                str(int(startup_timeout * 1000)),
                "--exit-on-stdin-eof",
            ]
            if strict_g1:
                cmd.append("--strict-g1")
            if api_key:
                cmd.extend(["--api-key", api_key])
            if shell:
                cmd.append("--shell")
            if ubuntu_tarball:
                cmd.extend(["--ubuntu-tarball", ubuntu_tarball])
            if bind_host:
                cmd.extend(["--bind-host", bind_host])
            for cidr in egress_uplink_allow or ():
                cmd.extend(["--egress-uplink-allow", cidr])

            self._log_fh = open(self._log_path, "wb")
            self._proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=self._log_fh,
                stderr=subprocess.STDOUT,
                start_new_session=(os.name == "posix"),
            )

            deadline = time.monotonic() + startup_timeout
            while time.monotonic() < deadline:
                if os.path.isfile(env_file):
                    with open(env_file, "r", encoding="utf-8") as fh:
                        text = fh.read()
                    parsed: dict[str, str] = {}
                    for raw_line in text.splitlines():
                        line = raw_line.strip()
                        if "=" in line and not line.startswith("#"):
                            k, v = line.split("=", 1)
                            parsed[k.strip()] = v.strip()
                    if parsed.get("RVISOR_API_URL"):
                        self.api_url = parsed["RVISOR_API_URL"]
                        self.rpc_url = parsed.get("RVISOR_RPC_URL") or None
                        self.data_url = parsed.get("RVISOR_DATA_URL") or None
                        self.spec_digest = parsed.get("RVISOR_SPEC_DIGEST") or None
                        self.image_digest = parsed.get("RVISOR_IMAGE_DIGEST") or None
                        self.shell_spec_digest = parsed.get("RVISOR_SHELL_SPEC_DIGEST") or None
                        self.ubuntu_image_id = parsed.get("RVISOR_UBUNTU_IMAGE_ID") or None
                        break
                if self._proc.poll() is not None:
                    break
                time.sleep(0.025)

            if not self.api_url:
                logs = self._read_logs()
                rc = self._proc.poll()
                raise RuntimeError(
                    f"`rvisor local up --mode {mode} --worker {worker}` failed to start "
                    f"(rc={rc}):\n{logs}"
                )
        except BaseException:
            self.close()
            raise

    def _read_logs(self) -> str:
        try:
            if self._log_fh is not None:
                self._log_fh.flush()
            with open(self._log_path, "r", encoding="utf-8", errors="replace") as fh:
                return fh.read()[-4000:]
        except OSError:
            return ""

    def close(self) -> None:
        proc = self._proc
        self._proc = None
        try:
            if proc is not None:
                try:
                    if proc.stdin is not None:
                        proc.stdin.close()
                except OSError:
                    pass
                if proc.poll() is None:
                    try:
                        proc.wait(timeout=3.0)
                    except subprocess.TimeoutExpired:
                        # SIGTERM the exact PID so `rvisor`'s Drop reaps its stack children;
                        # they lead their own process groups, so the SIGKILL fallback cannot.
                        proc.terminate()
                        try:
                            proc.wait(timeout=10.0)
                        except subprocess.TimeoutExpired:
                            if os.name == "posix":
                                try:
                                    os.killpg(proc.pid, signal.SIGKILL)
                                except ProcessLookupError:
                                    pass
                            else:
                                proc.kill()
                            try:
                                proc.wait(timeout=2.0)
                            except subprocess.TimeoutExpired:
                                pass
        finally:
            if self._log_fh is not None:
                try:
                    self._log_fh.close()
                except OSError:
                    pass
                self._log_fh = None
            self._tmpdir.cleanup()


class _ManagedDataServer:
    """Best-effort RAII launcher for a locally built `rvisor-infra-data` binary."""

    def __init__(self, binary: str) -> None:
        self._tmpdir = tempfile.TemporaryDirectory(prefix="rvisor-e2e-data-")
        self._proc: subprocess.Popen[bytes] | None = None
        self.url: str | None = None
        try:
            state_dir = os.path.join(self._tmpdir.name, "data-state")
            addr_file = os.path.join(self._tmpdir.name, "data.addr")
            os.makedirs(state_dir, exist_ok=True)
            self._proc = subprocess.Popen(
                [
                    binary,
                    "--listen",
                    "127.0.0.1:0",
                    "--state-dir",
                    state_dir,
                    "--addr-file",
                    addr_file,
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            deadline = time.monotonic() + 3.0
            while time.monotonic() < deadline:
                if os.path.isfile(addr_file):
                    with open(addr_file, "r", encoding="utf-8") as fh:
                        text = fh.read().strip()
                    if text:
                        self.url = text.splitlines()[0].strip()
                        break
                if self._proc.poll() is not None:
                    break
                time.sleep(0.02)
            if not self.url:
                self.close()
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        if self._proc is not None:
            if self._proc.poll() is None:
                self._proc.terminate()
                try:
                    self._proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    self._proc.kill()
                    self._proc.wait(timeout=2.0)
            self._proc = None
        self._tmpdir.cleanup()


_FN_MODULE = """import time


def work(x, nap=0.0):
    time.sleep(nap)
    return x * 2
"""
_FN_CALLER = """import json, sys, time, rvisor
fn = rvisor.DeployedFunction(sys.argv[1], tenant_id=int(sys.argv[2]))
start = time.monotonic()
try:
    r = fn.call(*json.loads(sys.argv[3]), _deadline=float(sys.argv[4]))
    out = {"value": r.value, "job_id": r.job_id, "attempts": r.attempts}
except rvisor.FunctionDeadlineError as exc:
    out = {"deadline": str(exc)}
out["seconds"] = time.monotonic() - start
print(json.dumps(out))
"""
_FN_TENANT = 1


def run_fn_tier(*, strict: bool, python_image: bool) -> list[CaseResult]:
    """A deployed Python Function on a real stack: deployed by this process, called from fresh
    ones. Needs the image alias `ubuntu` to hold Python and the SDK (`e2e/python_image.py`)."""
    why = None
    if not python_image:
        why = "needs a stack whose `ubuntu` image holds Python and the SDK (e2e/python_image.py)"
    elif not _safe_data_url():
        why = "needs RVISOR_DATA_URL, the data service the stack's guests use"
    if why:
        return [CaseResult("fn", "deployed_function", "fail" if strict else "skip", 0.0, why)]

    def call(name: str, args: list, deadline: float) -> dict:
        """One call from a new Python process, as another program would make it."""
        proc = subprocess.run(
            [sys.executable, "-B", "-c", _FN_CALLER, name, str(_FN_TENANT), json.dumps(args), str(deadline)],
            capture_output=True, text=True, timeout=deadline + 60,
            env={**os.environ, "PYTHONPATH": _SDK_SRC},
        )
        if proc.returncode != 0:
            raise AssertionError(f"caller process exited {proc.returncode}: {proc.stderr[-400:]}")
        return json.loads(proc.stdout)

    def case_deployed_function() -> str:
        client = rvisor.Client()
        name = f"e2e-fn-{secrets.token_hex(4)}"
        with rvisor.Sandbox(image="ubuntu", argv=["/bin/sleep", "60"]) as probe:
            res = probe.exec("/usr/bin/python3", "-c", "import rvisor.replica", env={"PYTHONPATH": "/app"})
            if res.exit_code != 0:
                raise AssertionError(f"the `ubuntu` image cannot import the SDK: {res.stderr[-200:]}")
        with tempfile.TemporaryDirectory(prefix="rvisor-e2e-fn-") as tmp:
            path = Path(tmp) / "e2e_fn_app.py"
            path.write_text(_FN_MODULE, encoding="utf-8")
            spec = importlib.util.spec_from_file_location("e2e_fn_app", path)
            module = importlib.util.module_from_spec(spec)
            sys.modules["e2e_fn_app"] = module
            try:
                spec.loader.exec_module(module)
                pool = deploy_function(
                    module.work, name=name, image="ubuntu", python="/usr/bin/python3", env={"PYTHONPATH": "/app"},
                    tenant_id=_FN_TENANT, min_replicas=0, max_replicas=1,
                )
            finally:
                sys.modules.pop("e2e_fn_app", None)
        try:
            status = client.get_function_status(name, tenant_id=_FN_TENANT)
            before = sum(r.starting + r.ready for r in status.revisions)
            if before != 0 or not pool.spec_digest:
                raise AssertionError(f"expected no replica and a composed spec after deploy: {before}, {pool.spec_digest!r}")

            cold = call(name, [21], 120.0)
            if cold.get("value") != 42 or not cold.get("job_id"):
                raise AssertionError(f"cold call: {cold}")
            job = client.get_sandbox(cold["job_id"])
            if job.state != "running":
                raise AssertionError(f"the job that answered, {cold['job_id']}, is {job.state}")

            warm = call(name, [4], 30.0)
            if (warm.get("value"), warm.get("job_id")) != (8, cold["job_id"]):
                raise AssertionError(f"warm call did not reuse the replica: {warm} after {cold}")
            status = client.get_function_status(name, tenant_id=_FN_TENANT)
            replicas = sum(r.starting + r.ready for r in status.revisions)
            if replicas != 1:
                raise AssertionError(f"expected one replica, the status says {replicas}")

            late = call(name, [1, 30.0], 2.0)
            if "deadline" not in late or not 1.9 <= late["seconds"] < 8.0:
                raise AssertionError(f"a 30 s call with a 2 s deadline: {late}")
            after = call(name, [5], 20.0)
            if (after.get("value"), after.get("job_id")) != (10, cold["job_id"]) or after["seconds"] > 15.0:
                raise AssertionError(f"the replica was not free after the deadline: {after}")
            return (
                f"job={cold['job_id']} cold={cold['seconds']:.2f}s warm={warm['seconds']:.3f}s "
                f"deadline(2s)={late['seconds']:.2f}s next={after['seconds']:.3f}s"
            )
        finally:
            try:
                client.delete_function(name, tenant_id=_FN_TENANT)
            finally:
                client.close()

    return [_run_case("fn", "deployed_function_cold_warm_deadline", case_deployed_function, strict=strict)]


def _host_reachable_ipv4() -> str | None:
    """Return a non-loopback host IPv4 address reachable from guest sandboxes via host uplink."""
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.connect(("192.0.2.1", 80))
            ip = s.getsockname()[0]
            if ip and not ip.startswith("127."):
                return ip
    except OSError:
        pass
    try:
        ip = socket.gethostbyname(socket.gethostname())
        if ip and not ip.startswith("127."):
            return ip
    except OSError:
        pass
    return None


_WF_MODULE = """import rvisor

_TENANT_NS = "tenant-1"


def step_double(x, run_id):
    counts = rvisor.Dict("e2e-wf-step1-counts", namespace=_TENANT_NS, codec="bytes")
    raw = counts.get(run_id)
    n = int(raw.decode("ascii")) + 1 if raw is not None else 1
    counts.put(run_id, str(n).encode("ascii"))
    return x * 2


def step_add_ten_flaky(x, run_id):
    marker = rvisor.Dict("e2e-wf-step2-flaky", namespace=_TENANT_NS, codec="bytes")
    if marker.get(run_id) is None:
        marker.put(run_id, b"1")
        raise RuntimeError("forced transient step2 failure on attempt 1")
    return x + 10


def two_step_pipeline(x):
    run_id = rvisor.current_workflow_run_id()
    doubled = rvisor.workflow_step("double", x, run_id)
    return rvisor.workflow_step("add-ten", doubled, run_id)
"""

_WF_SUBMITTER = """import importlib.util, json, sys, time
import rvisor

wf_name, mod_path, tenant_id = sys.argv[1], sys.argv[2], int(sys.argv[3])
spec = importlib.util.spec_from_file_location("e2e_wf_app", mod_path)
mod = importlib.util.module_from_spec(spec)
sys.modules["e2e_wf_app"] = mod
spec.loader.exec_module(mod)

t0 = time.monotonic()
rvisor.deploy_workflow(
    mod.two_step_pipeline,
    steps={"double": mod.step_double, "add-ten": mod.step_add_ten_flaky},
    name=wf_name,
    image="ubuntu",
    python="/usr/bin/python3",
    env={"PYTHONPATH": "/app"},
    tenant_id=tenant_id,
    max_retries=2,
    runner_pool={"min_replicas": 0, "max_replicas": 1},
    step_pool={"min_replicas": 0, "max_replicas": 1},
)
deploy_s = time.monotonic() - t0
t1 = time.monotonic()
run = rvisor.DeployedWorkflow(wf_name, tenant_id=tenant_id).start(21, _deadline=180.0)
submit_s = time.monotonic() - t1
print(json.dumps({"run_id": run.run_id, "deploy_s": deploy_s, "submit_s": submit_s}))
"""

_WF_READER = """import json, sys, time
import rvisor

wf_name, run_id, tenant_id = sys.argv[1], sys.argv[2], int(sys.argv[3])
t0 = time.monotonic()
res = rvisor.DeployedWorkflow(wf_name, tenant_id=tenant_id).get_run(run_id).wait(timeout=180.0)
wait_s = time.monotonic() - t0
print(json.dumps({
    "value": res.value,
    "output_digest": res.output_digest,
    "wait_s": wait_s,
    "status": res.record.status.value,
    "runner_job_id": res.record.runner_job_id,
    "runner_attempt": res.record.runner_attempt,
    "steps": [
        {
            "step_key": s.step_key,
            "attempt": s.attempt,
            "status": s.status.value,
            "job_id": s.job_id,
            "output_digest": s.output_digest,
        }
        for s in res.record.steps
    ],
    "journal": res.journal,
}))
"""


def run_wf_tier(*, strict: bool, python_image: bool) -> list[CaseResult]:
    """Deployed two-step Workflow (#1932): Process A deploys & starts a run then exits;
    step 2 forces one retry; Process B retrieves verified output, job IDs, and journal by run_id."""
    why = None
    if not python_image:
        why = "needs a stack whose `ubuntu` image holds Python and the SDK (e2e/python_image.py)"
    elif not _safe_data_url():
        why = "needs RVISOR_DATA_URL, the data service the stack's guests use"
    if why:
        return [CaseResult("wf", "deployed_workflow_two_step_retry", "fail" if strict else "skip", 0.0, why)]

    def case_deployed_workflow() -> str:
        client = rvisor.Client()
        data = rvisor.DataClient()
        wf_name = f"e2e-wf-{secrets.token_hex(4)}"
        sub_env = {**os.environ, "PYTHONPATH": _SDK_SRC, "PYTHONDONTWRITEBYTECODE": "1"}

        try:
            with rvisor.Sandbox(image="ubuntu", argv=["/bin/sleep", "60"]) as probe:
                res = probe.exec(
                    "/usr/bin/python3", "-c", "import rvisor.workflow_runner", env={"PYTHONPATH": "/app"}
                )
                if res.exit_code != 0:
                    raise AssertionError(
                        f"the `ubuntu` image cannot import rvisor.workflow_runner: {res.stderr[-200:]}"
                    )

            with tempfile.TemporaryDirectory(prefix="rvisor-e2e-wf-") as tmp:
                mod_path = Path(tmp) / "e2e_wf_app.py"
                mod_path.write_text(_WF_MODULE, encoding="utf-8")

                # Process A: deploy workflow, start run, print run_id, and EXIT.
                proc_a = subprocess.run(
                    [sys.executable, "-B", "-c", _WF_SUBMITTER, wf_name, str(mod_path), str(_FN_TENANT)],
                    capture_output=True,
                    text=True,
                    timeout=120.0,
                    env=sub_env,
                    check=False,
                )
                if proc_a.returncode != 0:
                    raise AssertionError(f"submitter process exited {proc_a.returncode}: {proc_a.stderr[-600:]}")
                sub = json.loads(proc_a.stdout)
                run_id = sub["run_id"]

            # Process A has exited and its tempdir is gone; Process B attaches with ONLY (wf_name, run_id).
            proc_b = subprocess.run(
                [sys.executable, "-B", "-c", _WF_READER, wf_name, run_id, str(_FN_TENANT)],
                capture_output=True,
                text=True,
                timeout=200.0,
                env=sub_env,
                check=False,
            )
            if proc_b.returncode != 0:
                raise AssertionError(f"reader process exited {proc_b.returncode}: {proc_b.stderr[-600:]}")
            out = json.loads(proc_b.stdout)

            if out["value"] != 52:
                raise AssertionError(f"expected verified output 52, got {out}")
            if out["status"] != "succeeded":
                raise AssertionError(f"expected succeeded run status, got {out}")
            runner_job = out.get("runner_job_id")
            if not runner_job or out.get("runner_attempt") != 1:
                raise AssertionError(f"missing runner identity: {out}")

            steps = {s["step_key"]: s for s in out["steps"]}
            s1, s2 = steps.get("double"), steps.get("add-ten")
            if not s1 or s1["attempt"] != 1 or s1["status"] != "succeeded" or not s1["job_id"]:
                raise AssertionError(f"unexpected step1 record: {s1}")
            if not s2 or s2["attempt"] != 2 or s2["status"] != "succeeded" or not s2["job_id"]:
                raise AssertionError(f"unexpected step2 record: {s2}")
            if len({runner_job, s1["job_id"], s2["job_id"]}) != 3:
                raise AssertionError(
                    f"expected distinct runner/step1/step2 replica jobs, got runner={runner_job} s1={s1['job_id']} s2={s2['job_id']}"
                )

            # Verify every scheduled job ID is a real control-plane job.
            for label, jid in (("runner", runner_job), ("step1", s1["job_id"]), ("step2", s2["job_id"])):
                sb_info = client.get_sandbox(jid)
                if sb_info.job_id != jid:
                    raise AssertionError(f"{label} job lookup mismatch: {sb_info}")

            # Verify durable journal shows step1 once and step2 failed -> succeeded.
            journal = out["journal"]
            if len(journal) != 3:
                raise AssertionError(f"expected 3 journal events, got {journal}")
            if (journal[0]["step_key"], journal[0]["attempt"], journal[0]["status"]) != ("double", 1, "succeeded"):
                raise AssertionError(f"unexpected journal[0]: {journal[0]}")
            if (journal[1]["step_key"], journal[1]["attempt"], journal[1]["status"]) != ("add-ten", 1, "failed"):
                raise AssertionError(f"unexpected journal[1]: {journal[1]}")
            if (journal[2]["step_key"], journal[2]["attempt"], journal[2]["status"]) != ("add-ten", 2, "succeeded"):
                raise AssertionError(f"unexpected journal[2]: {journal[2]}")

            # Independent side-effect counter inside step1 proves step1 ran literally once.
            step1_count = rvisor.Dict(
                "e2e-wf-step1-counts", namespace=f"tenant-{_FN_TENANT}", codec="bytes", data_client=data
            ).get(run_id)
            if step1_count != b"1":
                raise AssertionError(f"expected step1 execution count b'1', got {step1_count!r}")

            return (
                f"run_id={run_id} value=52 runner={runner_job} step1={s1['job_id']}(att=1) "
                f"step2={s2['job_id']}(att=2) deploy={sub['deploy_s']:.2f}s "
                f"submit={sub['submit_s']:.2f}s wait={out['wait_s']:.2f}s"
            )
        finally:
            try:
                client.delete_workflow(wf_name, tenant_id=_FN_TENANT)
            except rvisor.RvisorError:
                pass
            for fn_name in (f"{wf_name}-runner", f"{wf_name}-s-double", f"{wf_name}-s-add-ten"):
                try:
                    client.delete_function(fn_name, tenant_id=_FN_TENANT)
                except rvisor.RvisorError:
                    pass
            data.close()
            client.close()

    return [_run_case("wf", "deployed_workflow_two_step_retry", case_deployed_workflow, strict=strict)]


def run_data_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []
    if not _safe_data_url():
        detail = "RVISOR_DATA_URL not set and no runnable rvisor-infra-data binary found"
        status = "fail" if strict else "skip"
        return [
            CaseResult(
                tier="data",
                name="data_service_available",
                status=status,
                duration_ms=0.0,
                detail=detail,
            )
        ]

    tag = secrets.token_hex(4)

    def case_ring_batch_multi_reader_lag_and_seek() -> str:
        with rvisor.Ring(capacity=8) as ring:
            s0 = ring.append("item-0")
            if s0 != 0:
                raise AssertionError(f"expected first seq 0, got {s0}")
            batch = ring.append_many(["item-1", "item-2", "item-3"])
            if (batch.first_seq, batch.last_seq, batch.tail_seq) != (1, 3, 4):
                raise AssertionError(f"unexpected batch result: {batch}")

            r1 = ring.read(reader="r1")
            if [e.value for e in r1] != ["item-0", "item-1", "item-2", "item-3"]:
                raise AssertionError(f"unexpected r1 entries: {r1}")
            if ring.read(reader="r1") != []:
                raise AssertionError("expected empty read after catching up to tail")

            # Independent reader starts from beginning.
            r2 = ring.read(reader="r2", from_seq=0, max_items=2)
            if [e.value for e in r2] != ["item-0", "item-1"]:
                raise AssertionError(f"unexpected r2 entries: {r2}")

            # Overflow ring past capacity=8 so r2 falls behind earliest_seq.
            ring.append_many([f"item-{i}" for i in range(4, 16)])
            try:
                ring.read(reader="r2")
                raise AssertionError("expected RingLaggedError for lagged reader r2")
            except rvisor.RingLaggedError as exc:
                if exc.earliest_seq <= exc.requested_seq or exc.tail_seq < exc.earliest_seq:
                    raise AssertionError(f"unexpected RingLaggedError bounds: {exc}")

            seek_res = ring.seek_earliest(reader="r2")
            recovered = ring.read(reader="r2")
            if not recovered or recovered[0].seq != seek_res.earliest_seq:
                raise AssertionError(f"seek recovery mismatch: {seek_res}, {recovered}")

            st = ring.stats()
            if st.capacity != 8 or st.length > 8:
                raise AssertionError(f"unexpected ring stats: {st}")
            return f"tail={st.tail_seq}, earliest={st.earliest_seq}, recovered={len(recovered)}"

    def case_queue_single_reader_and_competing_ack_nack() -> str:
        # 1. Single-reader fast path
        with rvisor.Queue(single_reader=True) as sq:
            sq.put("fast-0")
            sq.put_many(["fast-1", "fast-2"])
            m0 = sq.get()
            if m0 is None or m0.value != "fast-0" or m0.delivery_id != 0:
                raise AssertionError(f"unexpected single-reader message: {m0}")
            rest = sq.get_many(10)
            if [m.value for m in rest] != ["fast-1", "fast-2"]:
                raise AssertionError(f"unexpected single-reader batch: {rest}")
            if not sq.stats().single_reader:
                raise AssertionError("expected stats().single_reader == True")

        # 2. Competing multi-reader claim + nack redelivery + ack
        with rvisor.Queue(visibility_timeout=5.0) as mq:
            mq.put_many(["job-1", "job-2", "job-3"])
            if mq.backlog() != 3 or mq.len() != 3:
                raise AssertionError(f"expected backlog=3, got {mq.backlog()}")
            age_ms = mq.stats().oldest_queued_age_ms
            if age_ms is None or not 0 <= age_ms < 60_000:
                raise AssertionError(f"expected a small oldest_queued_age_ms, got {age_ms}")
            c1 = mq.get_many(2, consumer="worker-1")
            c2 = mq.get_many(2, consumer="worker-2")
            if len(c1) != 2 or len(c2) != 1:
                raise AssertionError(f"unexpected competing claims: {c1}, {c2}")
            st = mq.stats()
            if st.in_flight != 3 or st.queued != 0 or st.oldest_queued_age_ms is not None:
                raise AssertionError(f"unexpected stats during in-flight: {st}")

            requeued = mq.nack(c1[0].delivery_id)
            if requeued != 1:
                raise AssertionError(f"expected nack requeued=1, got {requeued}")
            redel = mq.get(consumer="worker-2")
            if redel is None or redel.value != c1[0].value or redel.attempts < 2:
                raise AssertionError(f"unexpected redelivery after nack: {redel}")

            acked = mq.ack(redel.delivery_id, c1[1].delivery_id, c2[0].delivery_id)
            if acked != 3 or mq.backlog() != 0:
                raise AssertionError(f"expected acked=3 & backlog=0, got acked={acked} backlog={mq.backlog()}")
            return f"single_reader=ok, competing acked={acked}, redelivered_attempts={redel.attempts}"

    def case_dict_crud_batch_keys_cas_tx_and_named_persistence() -> str:
        dict_name = f"e2e-dict-{tag}"
        d = rvisor.Dict(dict_name)
        try:
            d["k1"] = {"hello": 1}
            if d["k1"] != {"hello": 1} or "k1" not in d or len(d) != 1:
                raise AssertionError("basic dict CRUD mismatch")
            if d.get("missing", "fallback") != "fallback":
                raise AssertionError("dict default fallback mismatch")
            del d["k1"]
            if "k1" in d:
                raise AssertionError("dict delete failed")

            d.put_many({"pfx:a": 1, "pfx:b": 2, "other": 3})
            got = d.get_many(["pfx:a", "pfx:b", "missing"])
            if got != {"pfx:a": 1, "pfx:b": 2}:
                raise AssertionError(f"get_many mismatch: {got}")
            pfx_keys = set(d.keys(prefix=b"pfx:"))
            if pfx_keys != {b"pfx:a", b"pfx:b"}:
                raise AssertionError(f"keys(prefix=b'pfx:') mismatch: {pfx_keys}")
            if d.delete_many(["other"]) != 1:
                raise AssertionError("delete_many expected 1")

            if not d.cas("cas-k", rvisor.ABSENT, "v1"):
                raise AssertionError("insert-if-absent CAS failed")
            bad = d.cas("cas-k", "wrong", "v2")
            if bad or bad.current != "v1":
                raise AssertionError(f"mismatched CAS expected False & current='v1', got {bad}")
            if not d.cas("cas-k", "v1", "v2"):
                raise AssertionError("matching CAS failed")

            ver = d.version("cas-k")
            new_ver = d.transaction({"cas-k": ver, "absent-k": 0}, {"cas-k": "v3", "tx-k": 99})
            if new_ver <= ver:
                raise AssertionError(f"expected new_ver > {ver}, got {new_ver}")
            try:
                d.transaction({"cas-k": ver}, {"cas-k": "stale"})
                raise AssertionError("expected TxConflictError on stale version")
            except rvisor.TxConflictError:
                pass

            # Named persistence across handles.
            d2 = rvisor.Dict(dict_name)
            if d2["cas-k"] != "v3" or d2["tx-k"] != 99:
                raise AssertionError("named dict did not persist across handles")
            cleared = d2.clear()
            if cleared < 2 or len(d2) != 0:
                raise AssertionError(f"clear mismatch: cleared={cleared}, len={len(d2)}")
            return f"named={dict_name}, tx_ver={new_ver}, cleared={cleared}"
        finally:
            try:
                d.delete()
            except rvisor.RvisorError:
                pass

    def case_counter_ops_global_bounds_and_cas() -> str:
        with rvisor.Counter(consistency="global", min_value=0, max_value=10) as c:
            if c.get() != 0:
                raise AssertionError(f"expected initial 0, got {c.get()}")
            if c.inc() != 1 or c.inc(4) != 5 or c.dec(2) != 3 or c.add(7) != 10:
                raise AssertionError(f"unexpected counter arithmetic: {c.get()}")
            try:
                c.inc(1)
                raise AssertionError("expected BoundViolationError above max_value=10")
            except rvisor.BoundViolationError as exc:
                if exc.current_value != 10 or exc.min_value != 0 or exc.max_value != 10:
                    raise AssertionError(f"unexpected upper BoundViolationError: {exc}")

            if c.set(2) != 2:
                raise AssertionError("counter.set(2) failed")
            try:
                c.dec(5)
                raise AssertionError("expected BoundViolationError below min_value=0")
            except rvisor.BoundViolationError as exc:
                if exc.current_value != 2 or exc.min_value != 0 or exc.max_value != 10:
                    raise AssertionError(f"unexpected lower BoundViolationError: {exc}")

            if c.cas(999, 5) is not False:
                raise AssertionError("counter CAS mismatch should return False")
            if c.cas(2, 6) is not True or c.get() != 6:
                raise AssertionError("counter CAS match should update to 6")
            return "bounds=[0, 10], cas=ok, final=6"

    def case_lock_rlock_rwlock_and_ttl_lease_check() -> str:
        lk_name = f"e2e-lock-{tag}"
        rl_name = f"e2e-rlock-{tag}"
        rw_name = f"e2e-rwlock-{tag}"
        ttl_name = f"e2e-ttl-lock-{tag}"

        lk1 = rvisor.Lock(lk_name, ttl=5.0)
        lk2 = rvisor.Lock(lk_name, ttl=5.0)
        rl1 = rvisor.RLock(rl_name, ttl=5.0)
        rl2 = rvisor.RLock(rl_name, ttl=5.0)
        rw = rvisor.RWLock(rw_name, ttl=5.0)
        short1 = rvisor.Lock(ttl_name, ttl=0.15)
        short2 = rvisor.Lock(ttl_name, ttl=5.0)
        try:
            # Exclusive Lock + monotonic fencing token
            with lk1:
                t1 = lk1.fencing_token
                if t1 is None or t1 <= 0:
                    raise AssertionError(f"expected positive fencing_token, got {t1}")
                if lk2.try_acquire() is not None:
                    raise AssertionError("second holder acquired exclusive lock while held")
                info = lk1.check()
                if info.fencing_token != t1:
                    raise AssertionError(f"check token mismatch: {info}")
            with lk2:
                t2 = lk2.fencing_token
                if t2 is None or t2 <= t1:
                    raise AssertionError(f"fencing token not monotonic: {t2} <= {t1}")

            # Reentrant RLock
            with rl1:
                if rl1.depth != 1:
                    raise AssertionError(f"expected depth 1, got {rl1.depth}")
                with rl1:
                    if rl1.depth != 2:
                        raise AssertionError(f"expected depth 2, got {rl1.depth}")
                    if rl2.try_acquire() is not None:
                        raise AssertionError("other holder acquired held RLock")
                if rl1.depth != 1 or rl2.try_acquire() is not None:
                    raise AssertionError("RLock released prematurely after inner exit")
            h_rl2 = rl2.try_acquire()
            if h_rl2 is None:
                raise AssertionError("rl2 should acquire after rl1 outer release")
            rl2.release()

            # Shared/Exclusive RWLock
            with rw.read_lock() as r1:
                with rw.read_lock() as r2:
                    if r1.fencing_token <= 0 or r2.fencing_token <= 0:
                        raise AssertionError("expected valid reader tokens")
                    if rw.try_acquire_write() is not None:
                        raise AssertionError("writer acquired RWLock while readers held it")
            with rw.write_lock():
                if rw.try_acquire_read() is not None:
                    raise AssertionError("reader acquired RWLock while writer held it")
                if rw.try_acquire_write() is not None:
                    raise AssertionError("second writer acquired RWLock while writer held it")

            # TTL expiry -> LockExpiredError -> takeover -> LockTakenError
            h_short1 = short1.acquire(ttl=0.15)
            time.sleep(0.22)
            try:
                short1.check()
                raise AssertionError("expected LockExpiredError after TTL expiry")
            except rvisor.LockExpiredError as exc:
                if exc.last_token != h_short1.fencing_token:
                    raise AssertionError(f"unexpected LockExpiredError: {exc}")

            h_short2 = short2.acquire(ttl=5.0)
            try:
                short1.check()
                raise AssertionError("expected LockTakenError after another holder acquired lock")
            except rvisor.LockTakenError as exc:
                if exc.current_token != h_short2.fencing_token or exc.current_holder != short2.holder_id:
                    raise AssertionError(f"unexpected LockTakenError: {exc}")
            short2.release()

            return f"tokens={t1}->{t2}, rlock=reentrant, rwlock=ok, lease_expiry_takeover=ok"
        finally:
            for obj in (lk1, rl1, rw, short1):
                try:
                    obj.delete()
                except rvisor.RvisorError:
                    pass

    def case_future_handle_control_asyncio_error_and_fanout() -> str:
        handle, control = rvisor.Future()
        h_err, c_err = rvisor.Future()
        h_fan, c_fan = rvisor.Future()
        try:
            if handle.poll() is not None or handle.done():
                raise AssertionError("fresh future should be pending")
            blob = handle.serialize()
            reconstituted = rvisor.Future.from_handle(blob)

            def resolver() -> None:
                time.sleep(0.03)
                control.result({"answer": 42})

            t = threading.Thread(target=resolver, daemon=True)
            t.start()

            async def await_it() -> Any:
                return await reconstituted

            val = asyncio.run(await_it())
            t.join(timeout=2.0)
            if val != {"answer": 42}:
                raise AssertionError(f"unexpected future value: {val!r}")

            try:
                control.result("second")
                raise AssertionError("expected FutureResolvedError on double resolve")
            except rvisor.FutureResolvedError:
                pass

            # Error resolution
            c_err.err(RuntimeError("boom-e2e"))
            try:
                h_err.get(timeout=2.0)
                raise AssertionError("expected FutureError on error-resolved future")
            except rvisor.FutureError as exc:
                if "boom-e2e" not in exc.message:
                    raise AssertionError(f"unexpected FutureError message: {exc}")
            try:
                c_err.err("second-err")
                raise AssertionError("expected FutureResolvedError on second err()")
            except rvisor.FutureResolvedError:
                pass

            # At-least-once fanout subscribe + ack
            c_fan.result("fanout-msg")
            n1 = h_fan.subscribe("sub-1", timeout=2.0)
            n2 = h_fan.subscribe("sub-2", timeout=2.0)
            if n1 is None or n2 is None:
                raise AssertionError(f"missing fanout notifications: n1={n1}, n2={n2}")
            if n1.value != "fanout-msg" or n2.value != "fanout-msg":
                raise AssertionError(f"fanout payload mismatch: {n1}, {n2}")
            if not h_fan.ack(n1.delivery_id) or not n2.ack():
                raise AssertionError("fanout notification ack failed")

            return "await=ok, serialize=ok, error=ok, fanout_subs=2"
        finally:
            for obj in (control, c_err, c_fan):
                try:
                    obj.delete()
                except rvisor.RvisorError:
                    pass

    def case_ephemeral_vs_named_lifetimes() -> str:
        app = rvisor.App(f"e2e-life-{tag}")
        named_name = f"e2e-persist-{tag}"
        ephemeral_id = 0
        try:
            with app.run():
                eph = rvisor.Dict()
                eph["tmp"] = "ephemeral-val"
                ephemeral_id = eph.object_id

                named = app.dict(named_name)
                named["keep"] = "persisted-val"

            # Named object MUST survive app.run() exit.
            reopened = app.dict(named_name)
            if reopened["keep"] != "persisted-val":
                raise AssertionError("named dict did not survive app.run() exit")

            # Ephemeral object MUST be automatically reaped on app.run() exit.
            with rvisor.connect_data() as dc:
                try:
                    dc.dict_len(ephemeral_id)
                    raise AssertionError(f"ephemeral object {ephemeral_id} was not reaped on app.run() exit")
                except rvisor.DataError as exc:
                    if exc.status_code != int(rvisor.StatusCode.NOT_FOUND):
                        raise AssertionError(
                            f"expected NotFound (3) for reaped ephemeral object, got {exc}"
                        )
            return f"reaped ephemeral_id={ephemeral_id}, persisted={named_name}"
        finally:
            try:
                app.dict(named_name).delete()
            except rvisor.RvisorError:
                pass

    for name, fn in [
        ("ring_batch_multi_reader_lag_and_seek", case_ring_batch_multi_reader_lag_and_seek),
        ("queue_single_reader_and_competing_ack_nack", case_queue_single_reader_and_competing_ack_nack),
        ("dict_crud_batch_keys_cas_tx_and_named_persistence", case_dict_crud_batch_keys_cas_tx_and_named_persistence),
        ("counter_ops_global_bounds_and_cas", case_counter_ops_global_bounds_and_cas),
        ("lock_rlock_rwlock_and_ttl_lease_check", case_lock_rlock_rwlock_and_ttl_lease_check),
        ("future_handle_control_asyncio_error_and_fanout", case_future_handle_control_asyncio_error_and_fanout),
        ("ephemeral_vs_named_lifetimes", case_ephemeral_vs_named_lifetimes),
    ]:
        results.append(_run_case("data", name, fn, strict=strict))
    return results


_FUNCTION_CLEANUP_TIMEOUT_SECS = 10.0


def run_compute_tier(*, strict: bool, spec_digest: str | None = None) -> list[CaseResult]:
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
        def case_functions_control_plane_crud() -> str:
            fn_name = f"e2e-fn-pool-{tag}"
            queue_id = 1000 + (int(tag, 16) % 100_000)
            spec_digest = "a" * 64
            with rvisor.Client() as client:
                created_ok = False
                deleted_ok = False
                try:
                    try:
                        created = client.create_function(
                            fn_name,
                            queue_id,
                            image=f"registry.local/{fn_name}:v1",
                            spec_digest=spec_digest,
                            tier=rvisor.JobTier.SPOT,
                            cpu_millis=500,
                            memory_mib=256,
                            target_concurrency=2,
                            min_replicas=0,
                            max_replicas=4,
                            queue_age_target_ms=250,
                        )
                    except rvisor.NotFoundError as exc:
                        raise rvisor.UnsupportedOperationError(
                            501,
                            f"control plane does not implement /v1/functions (HTTP 404: {exc.message})",
                        ) from exc
                    created_ok = True
                    if (
                        created.name != fn_name
                        or created.queue_object_id != queue_id
                        or created.spec_digest != spec_digest
                        or created.min_replicas != 0
                        or created.max_replicas != 4
                        or created.target_concurrency != 2
                        or created.queue_age_target_ms != 250
                    ):
                        raise AssertionError(f"unexpected created function pool: {created}")

                    fetched = client.get_function(fn_name)
                    if fetched != created:
                        raise AssertionError(f"get_function mismatch: {fetched} != {created}")

                    listed = client.list_functions()
                    if fn_name not in {f.name for f in listed.functions}:
                        raise AssertionError(f"{fn_name} missing from GET /v1/functions")

                    updated = client.update_function(
                        fn_name,
                        min_replicas=1,
                        max_replicas=8,
                        target_concurrency=4,
                        queue_age_target_ms=None,
                    )
                    if (
                        updated.min_replicas != 1
                        or updated.max_replicas != 8
                        or updated.target_concurrency != 4
                        or updated.queue_age_target_ms is not None
                    ):
                        raise AssertionError(f"unexpected updated function pool: {updated}")

                    refetched = client.get_function(fn_name)
                    if (
                        refetched.min_replicas != 1
                        or refetched.max_replicas != 8
                        or refetched.target_concurrency != 4
                        or refetched.queue_age_target_ms is not None
                    ):
                        raise AssertionError(f"updated function pool did not persist on GET: {refetched}")

                    internal_note = "internal=skipped(non-admin)"
                    try:
                        internal = client.list_internal_functions()
                    except rvisor.ApiError as exc:
                        if exc.status != 403:
                            raise
                    else:
                        if fn_name not in {f.name for f in internal.functions}:
                            raise AssertionError(f"{fn_name} missing from GET /v1/internal/functions")
                        internal_note = "internal=ok"

                    deleted = client.delete_function(fn_name)
                    deleted_ok = True
                    if not deleted.deleted or deleted.name != fn_name:
                        raise AssertionError(f"unexpected delete_function response: {deleted}")

                    try:
                        client.get_function(fn_name)
                    except rvisor.ApiError as exc:
                        if exc.status != 404:
                            raise AssertionError(f"expected 404 after delete_function, got {exc.status}")
                    else:
                        raise AssertionError(f"deleted function pool {fn_name} still resolved on GET")

                    return (
                        f"name={fn_name}, replicas=0..4->1..8, {internal_note}, delete+404=ok"
                    )
                finally:
                    if created_ok and not deleted_ok:
                        try:
                            client.delete_function(fn_name)
                        except rvisor.RvisorError:
                            pass

        def case_function_revisions_scale_status_and_conflict() -> str:
            effective_spec = spec_digest or os.environ.get("RVISOR_SPEC_DIGEST")
            if not effective_spec:
                raise rvisor.UnsupportedOperationError(
                    501,
                    "no seeded cold-boot spec_digest available for function replica scaling",
                )
            fn_name = f"e2e-fn-rev-{tag}"
            queue_id = 2000 + (int(tag, 16) % 100_000)
            alt_queue_id = queue_id + 1
            tid = 60000 + secrets.randbelow(30000)
            with rvisor.Client() as admin_client:
                try:
                    tenant = admin_client.create_tenant(
                        tid,
                        name=f"e2e-fn-rev-{tag}",
                        issue_key=True,
                    )
                except (rvisor.NotFoundError, rvisor.UnsupportedOperationError) as exc:
                    raise rvisor.UnsupportedOperationError(
                        501,
                        f"control plane does not implement /v1/tenants for function revision test: {exc}",
                    ) from exc
                if not tenant.api_key:
                    raise AssertionError(f"create_tenant({tid}, issue_key=True) returned no api_key")

                with rvisor.connect(api_url, api_key=tenant.api_key) as tenant_client:
                    created_ok = False
                    deleted_ok = False
                    created_tid = tenant.tenant_id
                    body_exc: BaseException | None = None
                    try:
                        try:
                            created = tenant_client.create_function(
                                fn_name,
                                queue_id,
                                spec_digest=effective_spec,
                                tier=rvisor.JobTier.SPOT,
                                cpu_millis=500,
                                memory_mib=256,
                                target_concurrency=2,
                                max_concurrency=4,
                                min_replicas=0,
                                max_replicas=4,
                            )
                        except rvisor.NotFoundError as exc:
                            raise rvisor.UnsupportedOperationError(
                                501,
                                f"control plane does not implement /v1/functions (HTTP 404: {exc.message})",
                            ) from exc
                        created_ok = True
                        created_tid = created.tenant_id
                        if (
                            created.tenant_id != tid
                            or created.revision != 1
                            or created.max_concurrency != 4
                            or created.next_revision != 2
                        ):
                            raise AssertionError(
                                f"unexpected created function revision fields: {created}"
                            )

                        now_ms = int(time.time() * 1000)
                        up_sample = rvisor.FunctionQueueSample(
                            queued=2,
                            in_flight=0,
                            oldest_queued_age_ms=50,
                            sampled_at_unix_ms=now_ms,
                        )
                        try:
                            scaled_up = admin_client.scale_internal_function(
                                created.tenant_id,
                                fn_name,
                                created.revision,
                                1,
                                up_sample,
                            )
                        except rvisor.ApiError as exc:
                            if exc.status in (403, 404, 503):
                                raise rvisor.UnsupportedOperationError(
                                    501,
                                    f"/v1/internal/functions/scale unavailable (HTTP {exc.status}: {exc.message})",
                                ) from exc
                            raise
                        if scaled_up.revision != 1 or scaled_up.desired != 1:
                            raise AssertionError(f"unexpected scale-up response: {scaled_up}")

                        deadline = time.monotonic() + 30.0
                        ready_rev = None
                        last_status = None
                        while time.monotonic() < deadline:
                            last_status = tenant_client.get_function_status(fn_name)
                            rev_matches = [r for r in last_status.revisions if r.revision == 1]
                            if rev_matches and rev_matches[0].ready == 1:
                                ready_rev = rev_matches[0]
                                break
                            time.sleep(0.1)
                        if ready_rev is None:
                            raise AssertionError(
                                f"function {fn_name} rev 1 did not reach ready=1 within 30s; last={last_status}"
                            )
                        if (
                            not ready_rev.current
                            or ready_rev.sample is None
                            or ready_rev.sample.queued != 2
                        ):
                            raise AssertionError(
                                f"unexpected revision status after scale-up: {ready_rev}"
                            )

                        # Patch with wrong expected_revision must raise RevisionConflictError carrying next_revision=2.
                        try:
                            tenant_client.update_function(
                                fn_name,
                                spec_digest=effective_spec,
                                queue_object_id=alt_queue_id,
                                expected_revision=99,
                            )
                        except rvisor.RevisionConflictError as exc:
                            if exc.status != 409 or exc.next_revision != 2:
                                raise AssertionError(
                                    f"unexpected RevisionConflictError: status={exc.status}, next={exc.next_revision}"
                                ) from exc
                        else:
                            raise AssertionError(
                                "expected RevisionConflictError for wrong expected_revision=99"
                            )

                        down_sample = rvisor.FunctionQueueSample(
                            queued=0,
                            in_flight=0,
                            oldest_queued_age_ms=0,
                            sampled_at_unix_ms=int(time.time() * 1000),
                        )
                        scaled_down = admin_client.scale_internal_function(
                            created.tenant_id,
                            fn_name,
                            created.revision,
                            0,
                            down_sample,
                        )
                        if scaled_down.desired != 0:
                            raise AssertionError(f"unexpected scale-down response: {scaled_down}")

                        deadline = time.monotonic() + 30.0
                        zero_rev = None
                        while time.monotonic() < deadline:
                            last_status = tenant_client.get_function_status(fn_name)
                            rev_matches = [r for r in last_status.revisions if r.revision == 1]
                            if (
                                rev_matches
                                and rev_matches[0].desired == 0
                                and rev_matches[0].starting == 0
                                and rev_matches[0].ready == 0
                                and rev_matches[0].stopping == 0
                            ):
                                zero_rev = rev_matches[0]
                                break
                            time.sleep(0.1)
                        if zero_rev is None:
                            raise AssertionError(
                                f"function {fn_name} rev 1 did not drain to 0 within 30s; last={last_status}"
                            )

                        deleted = tenant_client.delete_function(fn_name)
                        deleted_ok = True
                        if not deleted.deleted or deleted.name != fn_name:
                            raise AssertionError(f"unexpected delete_function response: {deleted}")

                        try:
                            tenant_client.get_function(fn_name)
                        except rvisor.NotFoundError:
                            pass
                        else:
                            raise AssertionError(f"deleted function {fn_name} still resolved on GET")

                        return (
                            f"tenant={tid}, name={fn_name}, scale=0->1(ready)->0, conflict_next=2, delete+404=ok"
                        )
                    except BaseException as exc:
                        body_exc = exc
                        raise
                    finally:
                        if created_ok and not deleted_ok:
                            try:
                                admin_client.scale_internal_function(
                                    created_tid,
                                    fn_name,
                                    1,
                                    0,
                                    rvisor.FunctionQueueSample(
                                        queued=0,
                                        in_flight=0,
                                        oldest_queued_age_ms=0,
                                        sampled_at_unix_ms=int(time.time() * 1000),
                                    ),
                                )
                            except rvisor.RvisorError:
                                pass
                            cleanup_deadline = time.monotonic() + _FUNCTION_CLEANUP_TIMEOUT_SECS
                            last_del_err: Exception | None = None
                            while True:
                                try:
                                    tenant_client.delete_function(fn_name)
                                    deleted_ok = True
                                    break
                                except rvisor.NotFoundError:
                                    deleted_ok = True
                                    break
                                except rvisor.RvisorError as exc:
                                    last_del_err = exc
                                    remaining = cleanup_deadline - time.monotonic()
                                    if remaining <= 0:
                                        break
                                    time.sleep(min(0.25, remaining))
                            if not deleted_ok:
                                detail = (
                                    f"cleanup leaked function pool {fn_name} after "
                                    f"{_FUNCTION_CLEANUP_TIMEOUT_SECS:g}s: {last_del_err}"
                                )
                                if body_exc is not None:
                                    detail = f"{body_exc}; {detail}"
                                raise AssertionError(detail) from body_exc

        def case_cron_triggers_control_plane_crud() -> str:
            cron_name = f"e2e-cron-{tag}"
            target_fn = f"e2e-fn-target-{tag}"
            with rvisor.Client() as client:
                created_ok = False
                deleted_ok = False
                try:
                    try:
                        created = client.create_cron_trigger(
                            cron_name,
                            "*/5 * * * *",
                            target_function=target_fn,
                            at_least_once=True,
                            cancel_existing_run=False,
                            enabled=True,
                        )
                    except rvisor.NotFoundError as exc:
                        raise rvisor.UnsupportedOperationError(
                            501,
                            f"control plane does not implement /v1/triggers/cron (HTTP 404: {exc.message})",
                        ) from exc
                    created_ok = True
                    if (
                        created.name != cron_name
                        or created.expr != "*/5 * * * *"
                        or created.target_function != target_fn
                        or not created.enabled
                        or created.next_firing_unix_sec is None
                        or created.schedule_id <= 0
                    ):
                        raise AssertionError(f"unexpected created cron trigger: {created}")

                    fetched = client.get_cron_trigger(cron_name)
                    if fetched != created:
                        raise AssertionError(f"get_cron_trigger mismatch: {fetched} != {created}")

                    listed = client.list_cron_triggers()
                    if cron_name not in {t.name for t in listed.triggers}:
                        raise AssertionError(f"{cron_name} missing from GET /v1/triggers/cron")

                    paused = client.update_cron_trigger(cron_name, enabled=False)
                    if paused.enabled is not False or paused.next_firing_unix_sec is not None:
                        raise AssertionError(f"expected paused cron trigger, got: {paused}")

                    resumed = client.update_cron_trigger(
                        cron_name,
                        enabled=True,
                        expr="*/10 * * * *",
                    )
                    if (
                        resumed.enabled is not True
                        or resumed.expr != "*/10 * * * *"
                        or resumed.next_firing_unix_sec is None
                    ):
                        raise AssertionError(f"expected resumed cron trigger, got: {resumed}")

                    internal_note = "internal=skipped(non-admin)"
                    try:
                        internal = client.list_internal_cron_triggers()
                    except rvisor.ApiError as exc:
                        if exc.status != 403:
                            raise
                    else:
                        if cron_name not in {t.name for t in internal.triggers}:
                            raise AssertionError(
                                f"{cron_name} missing from GET /v1/internal/triggers/cron"
                            )
                        internal_note = "internal=ok"

                    deleted = client.delete_cron_trigger(cron_name)
                    deleted_ok = True
                    if not deleted.deleted or deleted.name != cron_name:
                        raise AssertionError(f"unexpected delete_cron_trigger response: {deleted}")

                    try:
                        client.get_cron_trigger(cron_name)
                    except rvisor.ApiError as exc:
                        if exc.status != 404:
                            raise AssertionError(
                                f"expected 404 after delete_cron_trigger, got {exc.status}"
                            )
                    else:
                        raise AssertionError(f"deleted cron trigger {cron_name} still resolved on GET")

                    return (
                        f"name={cron_name}, schedule_id={created.schedule_id}, "
                        f"pause+resume=ok, {internal_note}, delete+404=ok"
                    )
                finally:
                    if created_ok and not deleted_ok:
                        try:
                            client.delete_cron_trigger(cron_name)
                        except rvisor.RvisorError:
                            pass

        def case_version_endpoint_and_binary_version_header() -> str:
            status, headers, body = _http_request(api_url, "GET", "/v1/version")
            if status == 404:
                raise rvisor.UnsupportedOperationError(
                    501,
                    "control plane does not implement /v1/version (HTTP 404)",
                )
            if status != 200:
                raise AssertionError(f"GET /v1/version expected 200, got {status}: {body}")
            hdr_ver = headers.get("x-rvisor-binary-version")
            if hdr_ver != _BINARY_VERSION:
                raise AssertionError(
                    f"X-Rvisor-Binary-Version header mismatch: expected {_BINARY_VERSION!r}, got {hdr_ver!r}"
                )
            data = json.loads(body)
            if data.get("binary_version") != 1:
                raise AssertionError(f"/v1/version binary_version expected 1, got {data!r}")
            tag_val = data.get("binary_version_tag") or data.get("version_tag")
            if tag_val != _BINARY_VERSION:
                raise AssertionError(f"/v1/version tag expected {_BINARY_VERSION!r}, got {data!r}")

            hz_status, hz_headers, _ = _http_request(api_url, "GET", "/healthz", accept="text/plain")
            if hz_status != 200 or hz_headers.get("x-rvisor-binary-version") != _BINARY_VERSION:
                raise AssertionError(
                    f"GET /healthz header check failed: status={hz_status}, hdr={hz_headers.get('x-rvisor-binary-version')!r}"
                )
            return f"version=1, tag={tag_val}, header={hdr_ver}"

        def case_sandbox_constraints_and_attach_ticket() -> str:
            api_key = resolve_api_key()
            host_arch = "aarch64" if platform.machine().lower() in ("arm64", "aarch64") else "x86_64"
            create_payload: dict[str, Any] = {
                "request_id": secrets.token_hex(16),
                "arch": host_arch,
                "os": "linux",
                "region": "us-west",
                "vcpus": 0.25,
                "vcpus_limit": 0.5,
                "ram_mib": 256,
                "ram_mib_limit": 512,
                "disk_mib": 10240,
                "sensitive": False,
            }
            status, headers, body = _http_request(
                api_url,
                "POST",
                "/v1/sandboxes",
                api_key=api_key,
                json_body=create_payload,
            )
            if status == 404:
                raise rvisor.UnsupportedOperationError(
                    501,
                    "control plane does not implement POST /v1/sandboxes (HTTP 404)",
                )
            if status not in (200, 201):
                raise AssertionError(
                    f"POST /v1/sandboxes with #794 constraints expected 201, got {status}: {body}"
                )
            created = json.loads(body)
            job_id = created.get("job_id")
            if not isinstance(job_id, str) or not job_id:
                raise AssertionError(f"POST /v1/sandboxes missing job_id: {created!r}")

            try:
                # Wait briefly for placement so attach-ticket hits a placed/running sandbox when workers exist.
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline:
                    g_status, _, g_body = _http_request(
                        api_url, "GET", f"/v1/sandboxes/{job_id}", api_key=api_key
                    )
                    if g_status == 200:
                        g_data = json.loads(g_body)
                        if g_data.get("state") in ("placed", "running", "ready", "exited", "stopped"):
                            break
                    time.sleep(0.05)

                t_status, _, t_body = _http_request(
                    api_url,
                    "POST",
                    f"/v1/sandboxes/{job_id}/attach-ticket",
                    api_key=api_key,
                    json_body={"kind": "pty"},
                )
                if t_status == 404:
                    raise rvisor.UnsupportedOperationError(
                        501,
                        "control plane does not implement POST /v1/sandboxes/<id>/attach-ticket (HTTP 404)",
                    )
                if t_status == 200:
                    ticket_data = json.loads(t_body)
                    for req_key in (
                        "ticket",
                        "target_addr",
                        "target_kind",
                        "session_id",
                        "expires_at_unix_ms",
                        "fallback_attach_url",
                    ):
                        if req_key not in ticket_data or not ticket_data[req_key]:
                            raise AssertionError(
                                f"attach-ticket 200 response missing {req_key!r}: {ticket_data!r}"
                            )
                    if len(str(ticket_data["session_id"])) != 32:
                        raise AssertionError(f"unexpected attach-ticket session_id: {ticket_data!r}")
                    if ticket_data["target_kind"] not in ("worker", "edge"):
                        raise AssertionError(f"unexpected attach-ticket target_kind: {ticket_data!r}")
                    ticket_note = f"attach_ticket=200({ticket_data['target_kind']})"
                elif t_status == 501:
                    err_data = json.loads(t_body)
                    if err_data.get("error") != "attach_tickets_disabled":
                        raise AssertionError(f"unexpected 501 from attach-ticket: {err_data!r}")
                    ticket_note = "attach_ticket=501(attach_tickets_disabled)"
                elif t_status == 409:
                    err_data = json.loads(t_body)
                    if err_data.get("error") != "not_running":
                        raise AssertionError(f"unexpected 409 from attach-ticket: {err_data!r}")
                    ticket_note = "attach_ticket=409(not_running)"
                else:
                    raise AssertionError(
                        f"POST /v1/sandboxes/{job_id}/attach-ticket expected 200, 409, or 501, got {t_status}: {t_body}"
                    )
            finally:
                try:
                    _http_request(
                        api_url,
                        "POST",
                        f"/v1/sandboxes/{job_id}/terminate",
                        api_key=api_key,
                        json_body={"grace_ms": 1000},
                    )
                except Exception:
                    pass
            hdr_ver = headers.get("x-rvisor-binary-version", "n/a")
            return f"job_id={job_id}, arch={host_arch}, {ticket_note}, header={hdr_ver}"

        def case_workflows_control_plane_crud_and_run() -> str:
            wf_name = f"e2e-wf-{tag}"
            with rvisor.Client() as client:
                created_ok = False
                deleted_ok = False
                try:
                    try:
                        created = client.create_workflow(
                            wf_name,
                            description="e2e phase2 workflow",
                            steps=["prepare", "finish"],
                            max_retries=2,
                            timeout_ms=30_000,
                            enabled=True,
                        )
                    except rvisor.NotFoundError as exc:
                        raise rvisor.UnsupportedOperationError(
                            501,
                            f"control plane does not implement /v1/workflows (HTTP 404: {exc.message})",
                        ) from exc
                    created_ok = True
                    if created.name != wf_name or list(created.steps) != ["prepare", "finish"]:
                        raise AssertionError(f"unexpected created workflow: {created}")

                    fetched = client.get_workflow(wf_name)
                    if fetched.name != wf_name:
                        raise AssertionError(f"get_workflow mismatch: {fetched}")

                    listed = client.list_workflows()
                    if wf_name not in {w.name for w in listed.workflows}:
                        raise AssertionError(f"{wf_name} missing from GET /v1/workflows")

                    patched = client.patch_workflow(
                        wf_name,
                        description="e2e phase2 workflow updated",
                        max_retries=3,
                    )
                    if patched.max_retries != 3:
                        raise AssertionError(f"patch_workflow mismatch: {patched}")

                    idem_key = f"e2e-idem-{tag}"
                    run = client.start_workflow_run(wf_name, idempotency_key=idem_key)
                    run_dup = client.start_workflow_run(wf_name, idempotency_key=idem_key)
                    if run.run_id != run_dup.run_id:
                        raise AssertionError(
                            f"start_workflow_run idempotency mismatch: {run.run_id} != {run_dup.run_id}"
                        )

                    step_resp = client.record_workflow_step(
                        wf_name,
                        run.run_id,
                        "prepare",
                        status="succeeded",
                        output_digest="b" * 64,
                        complete_run="succeeded",
                    )
                    if step_resp.run_status.value != "succeeded":
                        raise AssertionError(f"unexpected workflow run status after step: {step_resp}")

                    got_run = client.get_workflow_run(wf_name, run.run_id)
                    if got_run.run_id != run.run_id or got_run.status.value != "succeeded":
                        raise AssertionError(f"get_workflow_run mismatch: {got_run}")

                    runs = client.list_workflow_runs(wf_name)
                    if run.run_id not in {r.run_id for r in runs.runs}:
                        raise AssertionError(f"{run.run_id} missing from list_workflow_runs")

                    del_resp = client.delete_workflow(wf_name)
                    if not del_resp.deleted:
                        raise AssertionError(f"delete_workflow returned deleted=False: {del_resp}")
                    deleted_ok = True
                    return f"name={wf_name}, run_id={run.run_id}, idem+step+delete=ok"
                finally:
                    if created_ok and not deleted_ok:
                        try:
                            client.delete_workflow(wf_name)
                        except rvisor.RvisorError:
                            pass

        def case_bare_runtime_admin_only_enforcement() -> str:
            tid = 40000 + secrets.randbelow(50000)
            with rvisor.Client() as client:
                try:
                    tenant = client.create_tenant(
                        tid,
                        name=f"e2e-bare-check-{tag}",
                        issue_key=True,
                    )
                except (rvisor.NotFoundError, rvisor.UnsupportedOperationError) as exc:
                    raise rvisor.UnsupportedOperationError(
                        501,
                        f"control plane does not implement /v1/tenants for bare-runtime check: {exc}",
                    ) from exc

            status, headers, body = _http_request(
                api_url,
                "POST",
                "/v1/sandboxes",
                api_key=tenant.api_key,
                json_body={"request_id": secrets.token_hex(16), "runtime": "bare"},
            )
            if status in (200, 201) and not resolve_api_key() and "x-rvisor-binary-version" not in headers:
                try:
                    created_id = json.loads(body).get("job_id")
                    if created_id:
                        _http_request(
                            api_url,
                            "POST",
                            f"/v1/sandboxes/{created_id}/terminate",
                            json_body={"grace_ms": 1000},
                        )
                except Exception:
                    pass
                raise rvisor.UnsupportedOperationError(
                    501,
                    "unauthenticated mock server does not enforce bare-runtime restriction",
                )
            if status != 403:
                raise AssertionError(
                    f"non-admin POST /v1/sandboxes runtime='bare' expected 403, got {status}: {body}"
                )
            data = json.loads(body)
            if data.get("error") != "forbidden_runtime":
                raise AssertionError(f"expected error='forbidden_runtime', got {data!r}")
            return f"tenant_id={tenant.tenant_id}, non_admin_bare=403(forbidden_runtime)"

        def case_snapshot_delete_endpoint_not_found_and_validation() -> str:
            missing_digest = "fe" * 32
            with rvisor.Client.from_env() as client:
                try:
                    client.delete_snapshot("not-a-digest")
                except ValueError:
                    pass
                else:
                    raise AssertionError("invalid digest should fail client-side validation")

                try:
                    client.delete_snapshot(missing_digest)
                except rvisor.NotFoundError as exc:
                    if exc.status == 404 and exc.code == "not_found":
                        raise rvisor.UnsupportedOperationError(
                            501,
                            f"control plane does not implement DELETE /v1/snapshots/<hex64>: {exc}",
                        ) from exc
                    if exc.status != 404 or exc.code != "snapshot_not_found":
                        raise AssertionError(
                            f"DELETE /v1/snapshots/<missing> expected 404/snapshot_not_found, got {exc.status}/{exc.code}"
                        ) from exc
                else:
                    raise AssertionError("DELETE /v1/snapshots/<missing> unexpectedly succeeded")
            return f"missing={missing_digest[:12]}... -> 404(snapshot_not_found), bad_digest=ValueError"

        def case_tunnel_get_or_create_stop_and_rotate() -> str:
            port = 8080
            public_port = 8081
            with rvisor.Client.from_env() as client:
                try:
                    sb_info = client.create_sandbox(request_id=secrets.token_hex(16))
                except (rvisor.NotFoundError, rvisor.UnsupportedOperationError) as exc:
                    raise rvisor.UnsupportedOperationError(
                        501,
                        f"control plane does not implement POST /v1/sandboxes: {exc}",
                    ) from exc

                sb = rvisor.Sandbox(client=client, _info=sb_info, _track=False)
                tunnel_created = False
                tunnel_stopped = False
                public_tunnel_created = False
                public_tunnel_stopped = False
                try:
                    try:
                        t1 = sb.tunnel(port)
                    except rvisor.ApiError as exc:
                        if exc.status in (404, 405):
                            raise rvisor.UnsupportedOperationError(
                                501,
                                "control plane does not implement /v1/sandboxes/<id>/tunnels",
                            ) from exc
                        raise
                    tunnel_created = True

                    # Get-or-create with the same exposure returns the same tunnel.
                    t2 = sb.tunnel(port)
                    if (
                        t2.tunnel_id != t1.tunnel_id
                        or t2.url != t1.url
                        or t2.token != t1.token
                        or t2.generation != 1
                    ):
                        raise AssertionError(
                            f"get-or-create mismatch: t1={t1!r} vs t2={t2!r}"
                        )

                    # List includes the live tunnel.
                    listed = sb.tunnels()
                    if t1.tunnel_id not in {t.tunnel_id for t in listed}:
                        raise AssertionError(
                            f"tunnel {t1.tunnel_id} missing from sb.tunnels(): {listed!r}"
                        )

                    # Conflicting exposure raises TunnelConflictError with current and changes nothing.
                    try:
                        sb.tunnel(port, public=True)
                    except rvisor.TunnelConflictError as exc:
                        if (
                            exc.current.tunnel_id != t1.tunnel_id
                            or exc.current.auth != rvisor.TunnelAuth.TOKEN
                        ):
                            raise AssertionError(
                                f"unexpected TunnelConflictError.current: {exc.current!r}"
                            ) from exc
                    else:
                        raise AssertionError(
                            "expected TunnelConflictError on conflicting exposure"
                        )

                    # Rotate advances generation to 2 and another holder picks it up via refresh().
                    old_token = t1.token
                    t1.rotate()
                    if t1.generation != 2 or not t1.token or t1.token == old_token:
                        raise AssertionError(
                            f"rotate did not advance generation/token: {t1!r}"
                        )
                    t2.refresh()
                    if t2.generation != 2 or t2.token != t1.token:
                        raise AssertionError(
                            f"refresh did not pick up rotated token: {t2!r}"
                        )

                    # Rotating from a mismatched generation raises TunnelGenerationConflictError with current.
                    try:
                        client.rotate_tunnel(sb.id, port, t1.tunnel_id, 99)
                    except rvisor.TunnelGenerationConflictError as exc:
                        if (
                            exc.current.tunnel_id != t1.tunnel_id
                            or exc.current.generation != 2
                        ):
                            raise AssertionError(
                                f"unexpected TunnelGenerationConflictError.current: {exc.current!r}"
                            ) from exc
                    else:
                        raise AssertionError(
                            "expected TunnelGenerationConflictError on mismatched generation rotate"
                        )

                    # Rotating a public tunnel raises TunnelNotTokenAuthError.
                    pub_t = sb.tunnel(public_port, public=True)
                    public_tunnel_created = True
                    try:
                        pub_t.rotate()
                    except rvisor.TunnelNotTokenAuthError:
                        pass
                    else:
                        raise AssertionError(
                            "expected TunnelNotTokenAuthError when rotating a public tunnel"
                        )
                    if not pub_t.stop():
                        raise AssertionError(f"expected pub_t.stop() == True for {pub_t!r}")
                    public_tunnel_stopped = True

                    # Stop removes the tunnel; stale handle stop() is False and refresh() raises TunnelGoneError.
                    if not t1.stop():
                        raise AssertionError(f"expected t1.stop() == True for {t1!r}")
                    tunnel_stopped = True
                    if t2.stop():
                        raise AssertionError(f"expected stale t2.stop() == False for {t2!r}")
                    try:
                        t2.refresh()
                    except rvisor.TunnelGoneError:
                        pass
                    else:
                        raise AssertionError(
                            "expected stale t2.refresh() to raise TunnelGoneError"
                        )

                    remaining = sb.tunnels()
                    if remaining:
                        raise AssertionError(
                            f"expected empty tunnel list after stop, got {remaining!r}"
                        )
                    return (
                        f"job_id={sb.id}, tunnel_id={t1.tunnel_id}, "
                        f"get_or_create+conflict+rotate+refresh+stop=ok"
                    )
                finally:
                    cleanup_errors: list[str] = []
                    for created, stopped, p in (
                        (tunnel_created, tunnel_stopped, port),
                        (public_tunnel_created, public_tunnel_stopped, public_port),
                    ):
                        if created and not stopped:
                            try:
                                sb.untunnel(p)
                            except rvisor.ApiError as exc:
                                if exc.status not in (404, 405, 501):
                                    cleanup_errors.append(f"untunnel({p}): {exc}")
                            except Exception as exc:
                                cleanup_errors.append(f"untunnel({p}): {exc}")
                    try:
                        sb.terminate(grace_ms=1000)
                    except rvisor.NotFoundError:
                        pass
                    except Exception as exc:
                        cleanup_errors.append(f"terminate({sb.id}): {exc}")
                    if cleanup_errors and sys.exc_info()[0] is None:
                        raise AssertionError(
                            "tunnel e2e cleanup failed: " + "; ".join(cleanup_errors)
                        )

        for name, fn in [
            ("version_endpoint_and_binary_version_header", case_version_endpoint_and_binary_version_header),
            ("sandbox_constraints_and_attach_ticket", case_sandbox_constraints_and_attach_ticket),
            ("workflows_control_plane_crud_and_run", case_workflows_control_plane_crud_and_run),
            ("bare_runtime_admin_only_enforcement", case_bare_runtime_admin_only_enforcement),
            ("snapshot_delete_endpoint_not_found_and_validation", case_snapshot_delete_endpoint_not_found_and_validation),
            ("functions_control_plane_crud", case_functions_control_plane_crud),
            ("function_revisions_scale_status_and_conflict", case_function_revisions_scale_status_and_conflict),
            ("cron_triggers_control_plane_crud", case_cron_triggers_control_plane_crud),
            ("tunnel_get_or_create_stop_and_rotate", case_tunnel_get_or_create_stop_and_rotate),
        ]:
            results.append(_run_case("compute", name, fn, strict=strict))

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
            mapped = mul_add.map([1, 2, 3, 4], _timeout=5.0)
            if mapped != [4, 7, 10, 13]:
                raise AssertionError(f"Function.map mismatch: {mapped}")
            if rev_bytes.remote(b"abc123", _timeout=5.0) != b"321cba":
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
            run = etl.start([1, 2, 3], schedule="batch", within=60.0)
            out = run.wait(timeout=10.0)
            if out != 112:
                raise AssertionError(f"workflow output mismatch: {out}")
            st = run.status()
            if st.state != "completed" or len(st.steps) != 5 or st.schedule != "batch":
                raise AssertionError(f"unexpected O(1) workflow status: {st}")
            # Fork from the deterministic sequential `prepare` prefix step (must NOT re-run `prepare`,
            # while re-running the parallel `load-*` fan-out and `transform` downstream).
            prepares_before = counts["prepare"]
            loads_before = counts["load"]
            forked = run.fork(from_step="prepare")
            fork_out = forked.wait(timeout=10.0)
            if fork_out != 112 or counts["prepare"] != prepares_before or counts["load"] != loads_before + 3:
                raise AssertionError(
                    f"fork replay failed: out={fork_out}, prepare={counts['prepare']} vs {prepares_before}, "
                    f"loads={counts['load']} vs {loads_before + 3}"
                )
            return f"out={out}, steps={len(st.steps)}, fork_skipped_prefix=ok"

    def case_cron_and_service_spec() -> str:
        app = rvisor.App(f"e2e-cron-{tag}")
        cron = rvisor.Cron("*/5 * * * *", at_least_once=True, cancel_existing_run=False)

        @app.workflow(trigger=cron)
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
            if r1.wait(timeout=5.0) != "tick:a":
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


_REMOTE_GUEST_OUTPUT = "not readable through the API yet (issue 356): exit status only"


def _ms_stats(vals: list[float]) -> dict[str, float]:
    s = sorted(vals)
    if not s:
        return {"n": 0}
    return {"n": len(s), "min": round(s[0], 3), "p50": round(_percentile(s, 50), 3), "max": round(s[-1], 3)}


_CLIENT_ENV_KEYS = (
    "RVISOR_API_URL",
    "RVISOR_API_KEY",
    "RVISOR_RPC_URL",
    "RVISOR_SPEC_DIGEST",
    "RVISOR_SHELL_SPEC_DIGEST",
    "RVISOR_UBUNTU_IMAGE_ID",
    "RVISOR_DATA_URL",
)


def _read_client_env(path: str) -> dict[str, str]:
    with open(path, "r", encoding="utf-8") as fh:
        pairs = [line.strip().partition("=") for line in fh]
    return {k: v for k, sep, v in pairs if sep and k in _CLIENT_ENV_KEYS and v}


def _shell_spec_digest(
    explicit: str | None,
    local_stack: str | None,
    client_env: Mapping[str, str],
    environ: Mapping[str, str],
) -> str | None:
    return (
        explicit
        or local_stack
        or client_env.get("RVISOR_SHELL_SPEC_DIGEST")
        or client_env.get("RVISOR_SPEC_DIGEST")
        or environ.get("RVISOR_SHELL_SPEC_DIGEST")
        or environ.get("RVISOR_SPEC_DIGEST")
    )


def _unauthenticated_status(url: str) -> int:
    parts = urlsplit(url)
    conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=10.0)
    try:
        conn.request("GET", "/v1/sandboxes")
        return conn.getresponse().status
    finally:
        conn.close()


def run_remote_tier(
    *, guest: rvisor.Image | None, iterations: int
) -> tuple[list[CaseResult], dict[str, Any]]:
    """Against a stack this run did not start: boot the seeded fixture, SIGTERM it, read its exit."""
    ready_ms: list[float] = []
    exit_ms: list[float] = []
    get_ms: list[float] = []
    exit_codes: list[int] = []
    sigterm_retries = 0

    def case_auth_enforced() -> str:
        status = _unauthenticated_status(resolve_api_url())
        if status != 401:
            raise AssertionError(f"GET /v1/sandboxes without a key returned {status}, expected 401")
        return "GET without a key -> 401"

    def case_health_and_workers() -> str:
        if not rvisor.health().ok:
            raise AssertionError("/healthz not ok")
        workers = rvisor.workers()
        if not workers:
            raise AssertionError("no worker joined the stack")
        return f"workers={len(workers)}"

    def boot_and_exit(settle_s: float = _GUEST_SIGTERM_SETTLE_S) -> None:
        nonlocal sigterm_retries
        assert guest is not None
        req_id = rvisor.generate_request_id()
        sb: rvisor.Sandbox | None = None
        try:
            t0 = time.perf_counter()
            sb = rvisor.Sandbox.create(image=guest, request_id=req_id, wait_ready=True)
            ready = (time.perf_counter() - t0) * 1000.0
            if sb.state != "running":
                raise AssertionError(f"guest {sb.id} is `{sb.state}` after create, expected `running`")
            for _ in range(10):
                t0 = time.perf_counter()
                if sb.status().is_exited:
                    raise AssertionError(f"guest {sb.id} exited before SIGTERM: {sb.info}")
                get_ms.append((time.perf_counter() - t0) * 1000.0)
            time.sleep(settle_s)
            t0 = time.perf_counter()
            sb.terminate()
            final = sb.wait(timeout=10.0, poll_interval=0.005)
            done = (time.perf_counter() - t0) * 1000.0
        except BaseException:
            # The request id names the sandbox even when the create call itself failed.
            try:
                (sb or rvisor.Sandbox.create(image=guest, request_id=req_id, wait_ready=False)).terminate()
            except rvisor.RvisorError as exc:
                held = sb.id if sb is not None else f"request_id={req_id}"
                print(f"[remote] could not terminate sandbox {held}; it may be left behind: {exc}", file=sys.stderr)
            raise
        if final.exit is None:
            raise AssertionError(f"guest {sb.id} has no exit record")
        if final.exit.exit_code == _SIGTERM_DEFAULT_EXIT and sigterm_retries == 0:
            sigterm_retries += 1
            return boot_and_exit(_GUEST_SIGTERM_RETRY_SETTLE_S)
        ready_ms.append(ready)
        exit_ms.append(done)
        exit_codes.append(final.exit.exit_code)
        if final.exit.exit_code != 0 or final.exit.exit_count != 1:
            raise AssertionError(f"expected exit_code=0 exit_count=1, got {final.exit}")

    def case_guest_lifecycle() -> str:
        if guest is None:
            raise RuntimeError(
                "no guest: pass --spec-digest <hex>, the RVISOR_SPEC_DIGEST value "
                "`rvisor local up --worker real` prints"
            )
        for _ in range(iterations):
            boot_and_exit()
        r, e = _ms_stats(ready_ms), _ms_stats(exit_ms)
        return (
            f"iters={iterations} create_to_ready_p50_ms={r['p50']:.2f} "
            f"terminate_to_exit_p50_ms={e['p50']:.2f} exit_code=0; guest output {_REMOTE_GUEST_OUTPUT}"
        )

    auth_case = (
        _run_case("remote", "auth_enforced", case_auth_enforced, strict=True)
        if resolve_api_key() is not None
        else CaseResult(tier="remote", name="auth_enforced", status="skip", duration_ms=0.0, detail="no key configured")
    )
    results = [auth_case] + [
        _run_case("remote", name, fn, strict=True)
        for name, fn in (
            ("health_and_workers", case_health_and_workers),
            ("guest_lifecycle", case_guest_lifecycle),
        )
    ]
    summary = {
        "api_url": _safe_api_url(),
        "transport": "rvrp" if os.environ.get("RVISOR_RPC_URL") else "http",
        "iterations": iterations,
        "create_to_ready_ms": _ms_stats(ready_ms),
        "terminate_to_exit_ms": _ms_stats(exit_ms),
        "get_sandbox_rtt_ms": _ms_stats(get_ms),
        "exit_codes": exit_codes,
        "sigterm_retries": sigterm_retries,
        "guest_output": _REMOTE_GUEST_OUTPUT,
        "ok": all(r.status != "fail" for r in results),
    }
    return results, summary


_SIM_SHELL_DUMMY_SPEC_DIGEST = "0" * 64


def _pty_read_until(
    master_fd: int,
    proc: subprocess.Popen[bytes],
    needles: tuple[bytes, ...],
    buf: bytearray,
    deadline: float,
) -> bytes:
    """Read from `master_fd` until any needle appears in `buf` or deadline/exit."""
    import select

    while True:
        for n in needles:
            if n in buf:
                return n
        rem = deadline - time.monotonic()
        if rem <= 0.0:
            raise AssertionError(
                f"timed out waiting for {[n.decode('utf-8', 'replace') for n in needles]!r}; "
                f"captured={buf[-600:].decode('utf-8', 'replace')!r}"
            )
        rlist, _, _ = select.select([master_fd], [], [], min(0.05, rem))
        if rlist:
            try:
                chunk = os.read(master_fd, 4096)
            except OSError:
                chunk = b""
            if chunk:
                buf.extend(chunk)
                continue
            # PTY EOF (slave closed)
            for n in needles:
                if n in buf:
                    return n
            raise AssertionError(
                f"rvisor shell closed pty before {[n.decode('utf-8', 'replace') for n in needles]!r} "
                f"(rc={proc.poll()}); captured={buf[-600:].decode('utf-8', 'replace')!r}"
            )
        if proc.poll() is not None:
            # Drain any remaining bytes buffered in the pty.
            while True:
                r2, _, _ = select.select([master_fd], [], [], 0.01)
                if not r2:
                    break
                try:
                    chunk = os.read(master_fd, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                buf.extend(chunk)
            for n in needles:
                if n in buf:
                    return n
            raise AssertionError(
                f"rvisor shell exited early (rc={proc.returncode}) before "
                f"{[n.decode('utf-8', 'replace') for n in needles]!r}; "
                f"captured={buf[-600:].decode('utf-8', 'replace')!r}"
            )


def run_shell_tier(
    *,
    rvisor_bin: str | None,
    spec_digest: str | None,
    is_sim: bool,
    step_timeout: float = 20.0,
) -> tuple[list[CaseResult], dict[str, Any]]:
    """Drive `rvisor shell` on a real Unix pty, check exit status, ephemeral cleanup, and output."""
    summary: dict[str, Any] = {
        "api_url": _safe_api_url(),
        "mode": "sim" if is_sim else "real",
        "first_prompt_ms": None,
        "exit_code": None,
        "job_id": None,
        "ok": False,
    }
    state: dict[str, Any] = {"before_ids": set(), "job_id": None, "marker": "rvisor-shell-e2e-ok"}

    def case_pty_interactive_and_exit_status() -> str:
        if os.name != "posix":
            raise _SkipCase("pty shell tier requires a POSIX host")
        import fcntl
        import pty
        import struct
        import termios

        bin_path = rvisor_bin or _find_workspace_binary("rvisor")
        if not bin_path:
            raise AssertionError(
                "could not find `rvisor` binary (run `cargo build -p rvisor` or pass `--rvisor-bin`)"
            )
        effective_digest = spec_digest or (_SIM_SHELL_DUMMY_SPEC_DIGEST if is_sim else None)
        if not effective_digest:
            raise AssertionError(
                "shell tier requires RVISOR_SHELL_SPEC_DIGEST / --spec-digest (or `--local-stack --worker real --shell`)"
            )

        client = rvisor.Client()
        try:
            state["before_ids"] = {sb.job_id for sb in client.list_sandboxes()}
        finally:
            client.close()

        master_fd, slave_fd = pty.openpty()
        proc: subprocess.Popen[bytes] | None = None
        buf = bytearray()
        try:
            winsz = struct.pack("HHHH", 24, 80, 0, 0)
            fcntl.ioctl(master_fd, termios.TIOCSWINSZ, winsz)

            cmd = [bin_path, "shell", "--spec-digest", effective_digest]
            env = os.environ.copy()
            t0 = time.monotonic()
            proc = subprocess.Popen(
                cmd,
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                env=env,
                start_new_session=True,
                close_fds=True,
            )
            os.close(slave_fd)
            slave_fd = -1

            deadline = time.monotonic() + step_timeout
            if is_sim:
                _pty_read_until(master_fd, proc, (b"sim$ ",), buf, deadline)
                first_prompt_ms = round((time.monotonic() - t0) * 1000.0, 2)
                summary["first_prompt_ms"] = first_prompt_ms
                os.write(master_fd, f"echo {state['marker']}\r".encode("utf-8"))
                # Wait for the echoed response line, not just the typed command echo.
                _pty_read_until(
                    master_fd,
                    proc,
                    (f"\r\n{state['marker']}\r\n".encode("utf-8"),),
                    buf,
                    deadline,
                )
                os.write(master_fd, b"exit 7\r")
            else:
                # Wait for any first output from the shell (prompt or banner).
                _pty_read_until(master_fd, proc, (b"#", b"$", b"\n"), buf, deadline)
                first_prompt_ms = round((time.monotonic() - t0) * 1000.0, 2)
                summary["first_prompt_ms"] = first_prompt_ms
                # Build the marker dynamically so raw PTY input echo cannot satisfy the check.
                os.write(
                    master_fd,
                    b"printf '%s-%s\\n' rvisor shell-e2e-ok; cat /etc/os-release\r",
                )
                _pty_read_until(master_fd, proc, (state["marker"].encode("utf-8"),), buf, deadline)
                _pty_read_until(master_fd, proc, (b"Ubuntu",), buf, deadline)
                if _safe_data_url():
                    os.write(
                        master_fd,
                        b"test -c /run/rvisor/data && printf '%s-%s\\n' rvisor data-dev-ok\r",
                    )
                    _pty_read_until(master_fd, proc, (b"rvisor-data-dev-ok",), buf, deadline)
                os.write(master_fd, b"exit 7\r")

            # Drain pty while waiting for exit.
            exit_deadline = time.monotonic() + step_timeout
            import select

            while proc.poll() is None:
                rem = exit_deadline - time.monotonic()
                if rem <= 0.0:
                    raise AssertionError(
                        f"rvisor shell did not exit after `exit 7`; captured={buf[-400:].decode('utf-8', 'replace')!r}"
                    )
                rlist, _, _ = select.select([master_fd], [], [], min(0.05, rem))
                if rlist:
                    try:
                        chunk = os.read(master_fd, 4096)
                    except OSError:
                        chunk = b""
                    if chunk:
                        buf.extend(chunk)

            rc = proc.returncode
            summary["exit_code"] = rc
            if rc != 7:
                raise AssertionError(
                    f"expected `rvisor shell` exit code 7 after `exit 7`, got {rc}; "
                    f"captured={buf[-600:].decode('utf-8', 'replace')!r}"
                )
            return (
                f"mode={summary['mode']} first_prompt_ms={summary['first_prompt_ms']:.2f} "
                f"exit_code={rc}"
            )
        finally:
            if proc is not None and proc.poll() is None:
                _terminate_process_group(proc)
            if slave_fd >= 0:
                try:
                    os.close(slave_fd)
                except OSError:
                    pass
            try:
                os.close(master_fd)
            except OSError:
                pass

    def case_ephemeral_cleanup_and_output() -> str:
        client = rvisor.Client()
        try:
            # `rvisor shell` exits as soon as the console Exit frame arrives; poll briefly
            # for the worker's exit record to settle in the control plane.
            poll_deadline = time.monotonic() + min(step_timeout, 5.0)
            sb = None
            while True:
                after = client.list_sandboxes()
                created = [s for s in after if s.job_id not in state["before_ids"]]
                if created:
                    sb = created[-1]
                    if sb.state == "exited":
                        break
                if time.monotonic() >= poll_deadline:
                    break
                time.sleep(0.05)
            if sb is None:
                raise AssertionError("shell session created no visible sandbox record")
            state["job_id"] = sb.job_id
            summary["job_id"] = sb.job_id
            if sb.state != "exited":
                raise AssertionError(
                    f"ephemeral shell sandbox {sb.job_id} expected state=exited, got {sb.state!r}"
                )
            out = client.sandbox_output(sb.job_id)
            text = out.data.decode("utf-8", errors="replace")
            if state["marker"] not in text:
                raise AssertionError(
                    f"sandbox_output({sb.job_id}) missing marker {state['marker']!r}; got {text[-300:]!r}"
                )
            return f"job_id={sb.job_id} state={sb.state} output_bytes={len(out.data)}"
        finally:
            client.close()

    results = [
        _run_case("shell", "pty_interactive_and_exit_status", case_pty_interactive_and_exit_status, strict=True),
        _run_case("shell", "ephemeral_cleanup_and_output", case_ephemeral_cleanup_and_output, strict=True),
    ]
    summary["ok"] = all(r.status != "fail" for r in results)
    return results, summary


def run_perf_tier(
    *,
    iterations: int,
    run_runtime_bench: bool,
    strict: bool,
    warden_bin: str | None = None,
    runsc_platform: str = "systrap",
    runtime_startup_iters: int = 5,
    runtime_syscall_iters: int = 50_000,
    runtime_pagefault_pages: int = 512,
) -> tuple[list[CaseResult], dict[str, Any] | None]:
    scoreboard_holder: list[dict[str, Any]] = []

    def case_scoreboard() -> str:
        if iterations < 1:
            raise ValueError(f"--perf-iters must be >= 1, got {iterations}")

        create_lats: list[float] = []
        terminate_lats: list[float] = []
        cycle_lats: list[float] = []

        # Warm up connection pool and server.
        for _ in range(min(5, max(1, iterations // 5))):
            sb = rvisor.Sandbox()
            sb.terminate()

        t_total_start = time.perf_counter()
        for _ in range(iterations):
            t0 = time.perf_counter_ns()
            sb = rvisor.Sandbox()
            t1 = time.perf_counter_ns()
            sb.terminate()
            t2 = time.perf_counter_ns()
            create_lats.append((t1 - t0) / 1e6)
            terminate_lats.append((t2 - t1) / 1e6)
            cycle_lats.append((t2 - t0) / 1e6)
        total_elapsed = time.perf_counter() - t_total_start

        create_lats.sort()
        terminate_lats.sort()
        cycle_lats.sort()

        scoreboard: dict[str, Any] = {
            "api_url": _safe_api_url(),
            "iterations": iterations,
            "total_elapsed_s": round(total_elapsed, 4),
            "cycles_per_sec": round(iterations / total_elapsed, 2) if total_elapsed > 0 else 0.0,
            "create_ms": {
                "mean": round(statistics.fmean(create_lats), 3),
                "p50": round(_percentile(create_lats, 50), 3),
                "p95": round(_percentile(create_lats, 95), 3),
                "p99": round(_percentile(create_lats, 99), 3),
            },
            "terminate_ms": {
                "mean": round(statistics.fmean(terminate_lats), 3),
                "p50": round(_percentile(terminate_lats, 50), 3),
                "p95": round(_percentile(terminate_lats, 95), 3),
                "p99": round(_percentile(terminate_lats, 99), 3),
            },
            "cycle_ms": {
                "mean": round(statistics.fmean(cycle_lats), 3),
                "p50": round(_percentile(cycle_lats, 50), 3),
                "p95": round(_percentile(cycle_lats, 95), 3),
                "p99": round(_percentile(cycle_lats, 99), 3),
            },
            "runtime_comparison": _collect_runtime_comparison(
                enabled=run_runtime_bench,
                warden_bin=warden_bin,
                runsc_platform=runsc_platform,
                startup_iters=runtime_startup_iters,
                syscall_iters=runtime_syscall_iters,
                pagefault_pages=runtime_pagefault_pages,
            ),
        }
        scoreboard_holder.append(scoreboard)
        return (
            f"iters={iterations}, create p50={scoreboard['create_ms']['p50']:.3f}ms "
            f"p99={scoreboard['create_ms']['p99']:.3f}ms, "
            f"term p50={scoreboard['terminate_ms']['p50']:.3f}ms, "
            f"throughput={scoreboard['cycles_per_sec']:.1f} cycles/s"
        )

    res = _run_case("perf", "create_terminate_scoreboard", case_scoreboard, strict=strict)
    return [res], (scoreboard_holder[0] if scoreboard_holder else None)


def _measure_command_ms(argv: list[str], runs: int, *, timeout_s: float = 30.0) -> dict[str, float]:
    lats: list[float] = []
    for _ in range(runs):
        t0 = time.perf_counter_ns()
        proc = subprocess.run(
            argv,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            timeout=timeout_s,
            check=False,
        )
        t1 = time.perf_counter_ns()
        if proc.returncode != 0:
            raise RuntimeError(
                f"command {' '.join(argv)} failed (rc={proc.returncode}): "
                f"{proc.stderr.decode('utf-8', errors='replace').strip()}"
            )
        lats.append((t1 - t0) / 1e6)
    lats.sort()
    return {
        "runs": runs,
        "p50_ms": round(_percentile(lats, 50), 3),
        "p95_ms": round(_percentile(lats, 95), 3),
        "min_ms": round(lats[0], 3),
        "max_ms": round(lats[-1], 3),
    }


def _summarize_rvisor_bench_column(col: Mapping[str, Any]) -> dict[str, Any]:
    startup = col.get("startup_ms", {})
    if startup.get("status") == "measured":
        out: dict[str, Any] = {
            "status": "measured",
            "p50_ms": startup["value"],
        }
        if col.get("release"):
            out["version"] = col["release"]
        if col.get("platform"):
            out["platform"] = col["platform"]
        return out
    return {
        "status": "unavailable",
        "reason": startup.get("reason", "not measured"),
        **({"version": col["release"]} if col.get("release") else {}),
        **({"platform": col["platform"]} if col.get("platform") else {}),
    }


def _terminate_process_group(proc: subprocess.Popen[str]) -> None:
    """Terminate a child process and its POSIX process group cleanly, then reap it."""
    if os.name == "posix":
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            proc.wait(timeout=2.0)
            return
        except subprocess.TimeoutExpired:
            pass
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    else:
        proc.kill()
    try:
        proc.communicate(timeout=5.0)
    except Exception:
        try:
            proc.wait(timeout=5.0)
        except Exception:
            pass


def _collect_runtime_comparison(
    *,
    enabled: bool,
    warden_bin: str | None = None,
    runsc_platform: str = "systrap",
    startup_iters: int = 5,
    syscall_iters: int = 50_000,
    pagefault_pages: int = 512,
) -> dict[str, Any]:
    """Three-column (`native` | `runsc` | `rvisor`) runtime comparison structure per AGENTS.md.

    Prefers the compiled `rvisor-bench runtime --json` scoreboard (which runs the
    freestanding multi-arch 6-syscall static ELF probe across start-up, syscall,
    page-fault, host PSS memory, snapshot, and restore), falling back to a minimal
    `/bin/true` spawn probe if `rvisor-bench` is not built on disk.
    """
    table: dict[str, Any] = {
        "enabled": enabled,
        "workload": "freestanding-static-elf (rvisor-bench)",
        "native": {"status": "skipped" if not enabled else "pending"},
        "runsc": {"status": "skipped" if not enabled else "pending"},
        "rvisor": {"status": "skipped" if not enabled else "pending"},
    }
    if not enabled:
        return table

    if startup_iters < 1:
        raise ValueError(f"--runtime-startup-iters must be >= 1, got {startup_iters}")
    if syscall_iters < 1:
        raise ValueError(f"--runtime-syscall-iters must be >= 1, got {syscall_iters}")
    if pagefault_pages < 1:
        raise ValueError(f"--runtime-pagefault-pages must be >= 1, got {pagefault_pages}")
    platform_clean = runsc_platform.strip()
    if not platform_clean:
        raise ValueError("--runsc-platform must not be empty")
    if warden_bin is not None:
        if not (os.path.isfile(warden_bin) and os.access(warden_bin, os.X_OK)):
            raise ValueError(f"--warden-bin does not exist or is not executable: {warden_bin}")

    bench_bin = _find_workspace_binary("rvisor-bench", prefer_release=True)
    if bench_bin:
        resolved_warden = warden_bin or _find_workspace_binary("rvisor-warden", prefer_release=True)
        cmd = [
            bench_bin,
            "runtime",
            "--json",
            "--startup-iters",
            str(startup_iters),
            "--syscall-iters",
            str(syscall_iters),
            "--pagefault-pages",
            str(pagefault_pages),
            "--runsc-platform",
            platform_clean,
        ]
        if resolved_warden:
            cmd.extend(["--warden-bin", resolved_warden])
        proc: subprocess.Popen[str] | None = None
        try:
            proc = subprocess.Popen(
                cmd,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                start_new_session=(os.name == "posix"),
            )
            stdout, stderr = proc.communicate(timeout=120.0)
            if proc.returncode == 0 and stdout.strip():
                data = json.loads(stdout)
                cols = data.get("columns", {})
                return {
                    "enabled": True,
                    "source": "rvisor-bench",
                    "bench_bin": bench_bin,
                    "warden_bin": resolved_warden,
                    "workload": data.get("workload_kind", "freestanding-static-elf"),
                    "host_os": data.get("host_os"),
                    "host_arch": data.get("host_arch"),
                    "host_cpus": data.get("host_cpus"),
                    "startup_iters": data.get("startup_iters"),
                    "syscall_iters": data.get("syscall_iters"),
                    "pagefault_pages": data.get("pagefault_pages"),
                    "columns": cols,
                    "native": _summarize_rvisor_bench_column(cols.get("native", {})),
                    "runsc": _summarize_rvisor_bench_column(cols.get("runsc", {})),
                    "rvisor": _summarize_rvisor_bench_column(cols.get("rvisor", {})),
                }
            stderr_snip = (stderr or "").strip().replace("\n", " ")[:300]
            if proc.returncode != 0:
                table["rvisor_bench_error"] = (
                    f"rvisor-bench exited rc={proc.returncode}: {stderr_snip or 'no stderr'}"
                )
            else:
                table["rvisor_bench_error"] = "rvisor-bench exited 0 with empty stdout"
        except subprocess.TimeoutExpired:
            if proc is not None:
                _terminate_process_group(proc)
            table["rvisor_bench_error"] = "rvisor-bench timed out after 120.0s"
        except Exception as exc:
            if proc is not None and proc.poll() is None:
                _terminate_process_group(proc)
            table["rvisor_bench_error"] = str(exc)

    table["source"] = "fallback-true"
    table["workload"] = "process spawn /bin/true"
    if "rvisor_bench_error" in table:
        table["rvisor"] = {
            "status": "unavailable",
            "reason": f"rvisor-bench failed ({table['rvisor_bench_error']})",
        }
    else:
        table["rvisor"] = {
            "status": "pending",
            "reason": "build `rvisor-bench` (and pass `--warden-bin` if needed) for full 3-column scoreboard",
        }

    true_bin = shutil.which("true") or "/bin/true"
    table["native"] = {
        "status": "measured",
        "command": [true_bin],
        **_measure_command_ms([true_bin], runs=10),
    }

    runsc_bin = shutil.which("runsc")
    if runsc_bin:
        ver_proc = subprocess.run(
            [runsc_bin, "--version"],
            capture_output=True,
            text=True,
            timeout=10.0,
            check=False,
        )
        version_line = (ver_proc.stdout.strip().splitlines() or ["unknown"])[0]
        # Isolate runsc state root in a fresh temporary directory (shared-machine hygiene).
        with tempfile.TemporaryDirectory(prefix="rvisor-runsc-root-") as runsc_root:
            cmd = [
                runsc_bin,
                f"--root={runsc_root}",
                f"--platform={platform_clean}",
                "--rootless",
                "--ignore-cgroups",
                "--network=none",
                "do",
                true_bin,
            ]
            try:
                metrics = _measure_command_ms(cmd, runs=5)
                table["runsc"] = {
                    "status": "measured",
                    "version": version_line,
                    "platform": platform_clean,
                    **metrics,
                }
            except Exception as exc:
                table["runsc"] = {
                    "status": "unavailable",
                    "version": version_line,
                    "platform": platform_clean,
                    "reason": str(exc),
                }
    else:
        table["runsc"] = {"status": "unavailable", "reason": "runsc not found in PATH"}

    return table


def _compare_scoreboards(current: dict[str, Any], baseline: dict[str, Any]) -> list[str]:
    lines: list[str] = []
    for metric in ("create_ms", "terminate_ms", "cycle_ms"):
        if metric not in current or metric not in baseline:
            continue
        for stat in ("p50", "p99"):
            cur = current[metric][stat]
            base = baseline[metric][stat]
            delta = cur - base
            pct = ((delta / base) * 100.0) if base > 0 else 0.0
            lines.append(f"  {metric}.{stat:<4}: {cur:.3f} ms vs {base:.3f} ms ({delta:+.3f} ms / {pct:+.1f}%)")
    cur_cols = (current.get("runtime_comparison") or {}).get("columns")
    base_cols = (baseline.get("runtime_comparison") or {}).get("columns")
    if isinstance(cur_cols, dict) and isinstance(base_cols, dict):
        for col_name in ("native", "runsc", "rvisor"):
            cc = cur_cols.get(col_name)
            bc = base_cols.get(col_name)
            if not (isinstance(cc, dict) and isinstance(bc, dict)):
                continue
            for field, unit in (
                ("startup_ms", "ms"),
                ("syscall_ns", "ns"),
                ("page_fault_us", "us"),
                ("memory_kib", "KiB"),
                ("snapshot_ms", "ms"),
                ("restore_ms", "ms"),
            ):
                cm = cc.get(field)
                bm = bc.get(field)
                if (
                    isinstance(cm, dict)
                    and isinstance(bm, dict)
                    and cm.get("status") == "measured"
                    and bm.get("status") == "measured"
                    and "value" in cm
                    and "value" in bm
                ):
                    cv = float(cm["value"])
                    bv = float(bm["value"])
                    delta = cv - bv
                    pct = ((delta / bv) * 100.0) if bv > 0 else 0.0
                    lines.append(
                        f"  runtime.{col_name}.{field:<14}: {cv:.3f} {unit} vs {bv:.3f} {unit} ({delta:+.3f} {unit} / {pct:+.1f}%)"
                    )
    return lines


def _format_runtime_table(rc: dict[str, Any]) -> str:
    cols = rc.get("columns")
    if rc.get("source") == "rvisor-bench" and isinstance(cols, dict):
        def fmt_metric(col: Mapping[str, Any], key: str) -> str:
            cell = col.get(key, {})
            if not isinstance(cell, dict):
                return "(n/a)"
            if cell.get("status") == "measured":
                val = float(cell["value"])
                unit = cell.get("unit", "")
                detail = cell.get("detail")
                return f"{val:.2f} {unit} ({detail})" if detail else f"{val:.2f} {unit}"
            return f"({cell.get('reason', cell.get('status', 'n/a'))})"

        native_c = cols.get("native", {})
        runsc_c = cols.get("runsc", {})
        rvisor_c = cols.get("rvisor", {})
        runsc_hdr = "runsc"
        if runsc_c.get("release") and runsc_c.get("platform"):
            runsc_hdr = f"runsc ({runsc_c['release']}, --platform={runsc_c['platform']})"
        elif runsc_c.get("platform"):
            runsc_hdr = f"runsc (--platform={runsc_c['platform']})"

        lines = [
            f"Workload: {rc.get('workload', 'n/a')}",
            f"  | Metric | native (host) | {runsc_hdr} | rvisor |",
            "  |---|---|---|---|",
        ]
        for label, key in (
            ("Start-up (p50)", "startup_ms"),
            ("Syscall (`getpid`)", "syscall_ns"),
            ("Page fault (4 KiB anon)", "page_fault_us"),
            ("Memory per sandbox (host PSS)", "memory_kib"),
            ("Snapshot", "snapshot_ms"),
            ("Restore", "restore_ms"),
        ):
            lines.append(
                f"  | {label} | {fmt_metric(native_c, key)} | {fmt_metric(runsc_c, key)} | {fmt_metric(rvisor_c, key)} |"
            )
        return "\n".join(lines)

    def fmt_cell(entry: dict[str, Any]) -> str:
        if entry.get("status") == "measured":
            if "min_ms" in entry:
                return f"p50={entry['p50_ms']:.2f}ms (min={entry['min_ms']:.2f}ms)"
            return f"p50={entry['p50_ms']:.2f}ms"
        reason = entry.get("reason", entry.get("status", "n/a"))
        return f"{entry.get('status', 'n/a')} ({reason})"

    runsc_hdr = "runsc"
    if rc.get("runsc", {}).get("version"):
        runsc_hdr = f"runsc ({rc['runsc']['version']}, {rc['runsc'].get('platform', 'systrap')})"
    note = (
        f"Note: rvisor-bench failed ({rc['rvisor_bench_error']}); fell back to /bin/true\n"
        if rc.get("rvisor_bench_error")
        else ""
    )
    return (
        f"{note}Workload: {rc.get('workload', 'n/a')}\n"
        f"  | native | {runsc_hdr} | rvisor |\n"
        f"  | {fmt_cell(rc['native'])} | {fmt_cell(rc['runsc'])} | {fmt_cell(rc['rvisor'])} |"
    )


_ALL_TIERS = ("g1", "rpc", "frontend", "m2", "m3", "m5", "net", "data", "compute", "perf")
_NAMED_ONLY_TIERS = ("remote", "shell", "fn", "wf")


def _positive_int(raw: str) -> int:
    try:
        val = int(raw)
    except ValueError as exc:
        raise argparse.ArgumentTypeError(f"invalid positive integer: {raw!r}") from exc
    if val < 1:
        raise argparse.ArgumentTypeError(f"must be >= 1, got {val}")
    return val


def _nonempty_str(raw: str) -> str:
    val = raw.strip()
    if not val:
        raise argparse.ArgumentTypeError("must not be empty")
    return val


def _parse_tiers(raw: str) -> list[str]:
    parts = [p.strip().lower() for p in raw.split(",") if p.strip()]
    if not parts or "all" in parts:
        return list(_ALL_TIERS)
    out: list[str] = []
    for p in parts:
        if p not in _ALL_TIERS + _NAMED_ONLY_TIERS:
            raise argparse.ArgumentTypeError(
                f"invalid tier {p!r} (expected one of {', '.join(_ALL_TIERS + _NAMED_ONLY_TIERS)}, all)"
            )
        if p not in out:
            out.append(p)
    return out


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Unified rvisor SDK end-to-end test suite")
    parser.add_argument(
        "--tier",
        "--tiers",
        dest="tiers",
        type=_parse_tiers,
        default=list(_ALL_TIERS),
        help="Milestone tier(s) to execute, comma-separated or 'all' (g1,rpc,frontend,m2,m3,m5,net,data,compute,perf; "
        "default: all), or 'remote'/'shell' (named only)",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Fail on HTTP 501 or missing data service instead of marking cases as skipped",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON report to stdout")
    parser.add_argument("--save", metavar="PATH", help="Save perf scoreboard JSON to PATH")
    parser.add_argument("--compare", metavar="PATH", help="Compare perf scoreboard against baseline JSON")
    parser.add_argument(
        "--perf-iters",
        type=int,
        default=50,
        help="Create+terminate iterations for the perf tier (default: 50)",
    )
    parser.add_argument(
        "--runtime-bench",
        action="store_true",
        help="Include 3-column (native | runsc | rvisor) runtime scoreboard in perf tier (via rvisor-bench)",
    )
    parser.add_argument(
        "--warden-bin",
        metavar="PATH",
        help="Optional path to rvisor-warden binary for --runtime-bench (auto-discovered if built)",
    )
    parser.add_argument(
        "--runsc-platform",
        type=_nonempty_str,
        default="systrap",
        help="gVisor runsc --platform value for --runtime-bench (default: systrap)",
    )
    parser.add_argument(
        "--runtime-startup-iters",
        type=_positive_int,
        default=5,
        help="Startup iterations for --runtime-bench (default: 5)",
    )
    parser.add_argument(
        "--runtime-syscall-iters",
        type=_positive_int,
        default=50_000,
        help="Syscall iterations for --runtime-bench (default: 50000)",
    )
    parser.add_argument(
        "--runtime-pagefault-pages",
        type=_positive_int,
        default=512,
        help="4 KiB pages touched for --runtime-bench (default: 512)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Start an ephemeral loopback mock control plane (and built rvisor-infra-data if present) for self-contained verification",
    )
    parser.add_argument(
        "--local-stack",
        action="store_true",
        help="Start an ephemeral `rvisor local up` stack (real Rust control-plane binaries) and run the suite against it",
    )
    parser.add_argument(
        "--local-mode",
        choices=("real", "auto", "sim"),
        default="real",
        help="Backend mode passed to `rvisor local up` when `--local-stack` is set (default: real)",
    )
    parser.add_argument(
        "--worker",
        choices=("null", "real", "warden"),
        default="null",
        help="Worker passed to `rvisor local up` when `--local-stack` is set: `real` (alias `warden`) boots "
        "seeded musl guests on rvisor-worker + rvisor-warden (default: null)",
    )
    parser.add_argument("--api-url", metavar="URL", help="API of a stack this run did not start (sets RVISOR_API_URL)")
    parser.add_argument(
        "--api-key-file",
        metavar="PATH",
        help="File holding that API's key (sets RVISOR_API_KEY_FILE; RVISOR_API_KEY is ignored)",
    )
    parser.add_argument(
        "--rpc-url",
        metavar="URL",
        help="That stack's RVRP endpoint (its RVISOR_RPC_URL, with the address the client reaches): sandbox "
        "lifecycle calls go over RVRP instead of HTTP",
    )
    parser.add_argument(
        "--client-env",
        metavar="PATH",
        help="The file `rvisor local up --client-env` wrote: RVISOR_API_URL, RVISOR_API_KEY, RVISOR_RPC_URL, "
        "RVISOR_SPEC_DIGEST and RVISOR_SHELL_SPEC_DIGEST (--api-url, --api-key-file, --rpc-url and --spec-digest "
        "win over it)",
    )
    parser.add_argument(
        "--spec-digest",
        metavar="HEX",
        help="Cold-boot spec of the guest that stack seeded. The g1, remote and shell tiers use it, and it wins "
        "over --client-env and the environment (default: RVISOR_SPEC_DIGEST from --client-env, then from the "
        "environment; the shell tier tries RVISOR_SHELL_SPEC_DIGEST before RVISOR_SPEC_DIGEST in each)",
    )
    parser.add_argument(
        "--remote-iters",
        type=_positive_int,
        default=5,
        help="Guest boot/SIGTERM/exit iterations for the remote tier (default: 5)",
    )
    parser.add_argument(
        "--shell",
        action="store_true",
        help="Pass `--shell` to `rvisor local up` when `--local-stack` is set (imports Ubuntu rootfs tarball)",
    )
    parser.add_argument(
        "--ubuntu-tarball",
        metavar="PATH",
        help="Pass `--ubuntu-tarball PATH` to `rvisor local up` when `--local-stack` is set",
    )
    parser.add_argument(
        "--rvisor-bin",
        metavar="PATH",
        help="Explicit path to the `rvisor` CLI binary (used by `--local-stack` and `--tier shell`)",
    )
    parser.add_argument(
        "--shell-timeout",
        type=float,
        default=20.0,
        help="Per-step timeout in seconds for `--tier shell` (default: 20.0)",
    )
    args = parser.parse_args(argv)
    if args.self_test and args.local_stack:
        parser.error("--self-test and --local-stack are mutually exclusive")
    remote_flags = args.api_url or args.api_key_file or args.spec_digest or args.client_env or args.rpc_url
    if remote_flags and (args.self_test or args.local_stack):
        parser.error(
            "--api-url/--rpc-url/--api-key-file/--spec-digest/--client-env target an existing stack; "
            "not with --self-test or --local-stack"
        )
    client_env: dict[str, str] = {}
    if args.client_env:
        try:
            client_env = _read_client_env(args.client_env)
        except OSError as exc:
            parser.error(f"cannot read --client-env: {exc}")
    api_url = args.api_url or client_env.get("RVISOR_API_URL")
    if api_url and urlsplit(api_url).hostname in ("0.0.0.0", "::"):
        parser.error(f"the stack listens on every interface ({api_url}); pass --api-url http://<its address>:<port>")
    tiers: list[str] = args.tiers
    if (
        args.local_stack
        and args.local_mode != "sim"
        and args.worker == "null"
        and (args.shell or args.ubuntu_tarball or "shell" in tiers)
    ):
        parser.error(
            "`--tier shell` / `--shell` with `--local-stack` requires `--worker real` or `--local-mode sim`"
        )
    needs_api = any(t in tiers for t in ("g1", "rpc", "frontend", "m2", "m3", "m5", "net", "perf", "remote", "shell", "fn", "wf"))
    needs_data = any(t in tiers for t in ("data", "compute"))

    mock_srv = None
    data_srv: _ManagedDataServer | None = None
    local_stack: _ManagedLocalStack | None = None
    old_url = os.environ.get("RVISOR_API_URL")
    old_key = os.environ.get("RVISOR_API_KEY")
    old_key_file = os.environ.get("RVISOR_API_KEY_FILE")
    old_data_url = os.environ.get("RVISOR_DATA_URL")
    old_rpc_url = os.environ.get("RVISOR_RPC_URL")
    managed_env = bool(args.self_test or args.local_stack or remote_flags)
    remote_summary: dict[str, Any] | None = None
    shell_summary: dict[str, Any] | None = None

    try:
        if args.self_test or args.local_stack:
            os.environ.pop("RVISOR_API_KEY_FILE", None)
        if api_url:
            os.environ["RVISOR_API_URL"] = api_url
        rpc_url = args.rpc_url or client_env.get("RVISOR_RPC_URL")
        if remote_flags:
            # Propagate explicit --rpc-url or RVISOR_RPC_URL from --client-env.
            os.environ.pop("RVISOR_RPC_URL", None)
            if rpc_url:
                os.environ["RVISOR_RPC_URL"] = rpc_url
        if args.api_key_file:
            os.environ.pop("RVISOR_API_KEY", None)
            os.environ["RVISOR_API_KEY_FILE"] = os.path.abspath(args.api_key_file)
        elif args.client_env:
            # A client file without a key (an `--insecure-no-auth` stack) must not send this shell's key.
            os.environ.pop("RVISOR_API_KEY_FILE", None)
            os.environ.pop("RVISOR_API_KEY", None)
            if "RVISOR_API_KEY" in client_env:
                os.environ["RVISOR_API_KEY"] = client_env["RVISOR_API_KEY"]
        rvisor.reset_default_client()
        if args.self_test:
            if needs_api:
                sys.path.insert(0, os.path.join(_REPO_ROOT, "python"))
                from tests.test_sdk import _MockControlPlane

                mock_srv = _MockControlPlane()
                os.environ["RVISOR_API_URL"] = mock_srv.url
                os.environ.pop("RVISOR_API_KEY", None)
                os.environ.pop("RVISOR_RPC_URL", None)
            if needs_data:
                # Hermetically isolate RVISOR_DATA_URL in --self-test mode.
                os.environ.pop("RVISOR_DATA_URL", None)
                data_bin = _find_data_binary()
                if data_bin:
                    candidate = _ManagedDataServer(data_bin)
                    if candidate.url:
                        data_srv = candidate
                        os.environ["RVISOR_DATA_URL"] = candidate.url
            rvisor.reset_default_client()
        elif args.local_stack:
            os.environ.pop("RVISOR_API_KEY", None)
            os.environ.pop("RVISOR_DATA_URL", None)
            os.environ.pop("RVISOR_RPC_URL", None)
            rvisor_bin = args.rvisor_bin or _find_workspace_binary("rvisor")
            if not rvisor_bin:
                raise RuntimeError(
                    "could not find `rvisor` binary for --local-stack (run `cargo build -p rvisor` or use `cargo xtask e2e --local-stack`)"
                )
            local_api_key = (
                f"rvk_e2e_{secrets.token_hex(12)}"
                if ("m5" in tiers or "net" in tiers or "rpc" in tiers or "remote" in tiers or "compute" in tiers or "fn" in tiers or "wf" in tiers)
                else None
            )
            needs_guest_root = "shell" in tiers or ("m2" in tiers and args.worker != "null")
            want_local_shell = bool(args.shell or args.ubuntu_tarball or (needs_guest_root and args.local_mode != "sim"))
            wf_bind_host: str | None = None
            wf_uplink_allow: list[str] | None = None
            if "wf" in tiers and args.local_mode != "sim" and args.worker == "real":
                wf_bind_host = _host_reachable_ipv4()
                if wf_bind_host:
                    wf_uplink_allow = [f"{wf_bind_host}/32"]
            local_stack = _ManagedLocalStack(
                rvisor_bin,
                mode=args.local_mode,
                worker=args.worker,
                capacity=max(256, args.perf_iters + 64),
                strict_g1=False,
                api_key=local_api_key,
                shell=want_local_shell,
                ubuntu_tarball=args.ubuntu_tarball,
                bind_host=wf_bind_host,
                egress_uplink_allow=wf_uplink_allow,
                startup_timeout=45.0 if (want_local_shell and args.worker != "null") else 15.0,
            )
            assert local_stack.api_url is not None
            os.environ["RVISOR_API_URL"] = local_stack.api_url
            if local_stack.api_key:
                os.environ["RVISOR_API_KEY"] = local_stack.api_key
            if local_stack.rpc_url:
                os.environ["RVISOR_RPC_URL"] = local_stack.rpc_url
            if local_stack.data_url:
                os.environ["RVISOR_DATA_URL"] = local_stack.data_url
            rvisor.reset_default_client()

        all_results: list[CaseResult] = []
        scoreboard: dict[str, Any] | None = None

        spec_digest = args.spec_digest or client_env.get("RVISOR_SPEC_DIGEST") or os.environ.get("RVISOR_SPEC_DIGEST")
        image_digest = os.environ.get("RVISOR_IMAGE_DIGEST")
        if local_stack is not None:
            spec_digest, image_digest = local_stack.spec_digest, local_stack.image_digest
        if args.local_stack and args.worker != "null" and not spec_digest:
            raise RuntimeError("`rvisor local up --worker real` did not report RVISOR_SPEC_DIGEST")
        guest = (
            rvisor.Image.cold_boot(spec_digest=spec_digest, image_digest=image_digest)
            if spec_digest and not args.self_test
            else None
        )

        if "g1" in tiers:
            all_results.extend(run_g1_tier(strict=args.strict, guest=guest))
        if "rpc" in tiers:
            # `rvisor local up --mode real` on Linux always starts the API with `--rpc-listen`.
            direct_real = (
                local_stack is not None and args.local_mode == "real" and sys.platform == "linux"
            )
            all_results.extend(run_rpc_tier(strict=args.strict, require_rpc=direct_real))
        if "frontend" in tiers:
            all_results.extend(run_frontend_tier(strict=args.strict))
        ubuntu = bool(
            (local_stack.ubuntu_image_id if local_stack else None)
            or client_env.get("RVISOR_UBUNTU_IMAGE_ID")
            or (not args.self_test and os.environ.get("RVISOR_UBUNTU_IMAGE_ID"))
        )
        if "m2" in tiers:
            all_results.extend(run_m2_tier(strict=args.strict, ubuntu=ubuntu))
        if "m3" in tiers:
            all_results.extend(run_m3_tier(strict=args.strict, guest=guest, ubuntu=ubuntu))
        if "fn" in tiers:
            # The callers are other processes; they find the stack's data service as this one does.
            data_url = (local_stack.data_url if local_stack else None) or client_env.get("RVISOR_DATA_URL")
            if data_url and not args.self_test:
                os.environ["RVISOR_DATA_URL"] = data_url
            all_results.extend(
                run_fn_tier(strict=args.strict, python_image=ubuntu and not args.self_test)
            )
        if "wf" in tiers:
            data_url = (local_stack.data_url if local_stack else None) or client_env.get("RVISOR_DATA_URL")
            if data_url and not args.self_test:
                os.environ["RVISOR_DATA_URL"] = data_url
            all_results.extend(
                run_wf_tier(strict=args.strict, python_image=ubuntu and not args.self_test)
            )
        if "m5" in tiers:
            all_results.extend(run_m5_tier(strict=args.strict))
        if "net" in tiers:
            all_results.extend(run_net_tier(strict=args.strict))
        if "data" in tiers:
            all_results.extend(run_data_tier(strict=args.strict))
        if "compute" in tiers:
            all_results.extend(run_compute_tier(strict=args.strict, spec_digest=spec_digest))
        if "perf" in tiers:
            perf_res, scoreboard = run_perf_tier(
                iterations=args.perf_iters,
                run_runtime_bench=args.runtime_bench,
                strict=args.strict,
                warden_bin=args.warden_bin,
                runsc_platform=args.runsc_platform,
                runtime_startup_iters=args.runtime_startup_iters,
                runtime_syscall_iters=args.runtime_syscall_iters,
                runtime_pagefault_pages=args.runtime_pagefault_pages,
            )
            all_results.extend(perf_res)
        if "remote" in tiers:
            remote_res, remote_summary = run_remote_tier(guest=guest, iterations=args.remote_iters)
            all_results.extend(remote_res)
        if "shell" in tiers:
            shell_spec_digest = _shell_spec_digest(
                args.spec_digest,
                local_stack.shell_spec_digest if local_stack is not None else None,
                client_env,
                os.environ,
            )
            shell_is_sim = bool(args.local_stack and args.local_mode == "sim")
            shell_res, shell_summary = run_shell_tier(
                rvisor_bin=args.rvisor_bin,
                spec_digest=shell_spec_digest,
                is_sim=shell_is_sim,
                step_timeout=args.shell_timeout,
            )
            all_results.extend(shell_res)

        if args.save and scoreboard is not None:
            with open(args.save, "w", encoding="utf-8") as fh:
                json.dump(scoreboard, fh, indent=2)

        comparison_lines: list[str] = []
        if args.compare and scoreboard is not None:
            with open(args.compare, "r", encoding="utf-8") as fh:
                baseline = json.load(fh)
            comparison_lines = _compare_scoreboards(scoreboard, baseline)

        passed = sum(1 for r in all_results if r.status == "pass")
        skipped = sum(1 for r in all_results if r.status == "skip")
        failed = sum(1 for r in all_results if r.status == "fail")

        report: dict[str, Any] = {
            "binary_version": _BINARY_VERSION,
            "environment": {
                "binary_version": _BINARY_VERSION,
                "python": platform.python_version(),
                "system": platform.system(),
                "release": platform.release(),
                "machine": platform.machine(),
                "cpu_count": os.cpu_count(),
                "self_test": args.self_test,
                "local_stack": args.local_stack,
                "local_mode": args.local_mode if args.local_stack else None,
                "worker": args.worker if args.local_stack else None,
                "api_url": _safe_api_url(),
                "rpc_url": os.environ.get("RVISOR_RPC_URL") or None,
                "data_url": _safe_data_url(),
            },
            "summary": {
                "passed": passed,
                "skipped": skipped,
                "failed": failed,
                "total": len(all_results),
            },
            "cases": [asdict(r) for r in all_results],
        }
        if scoreboard is not None:
            report["scoreboard"] = scoreboard
        if comparison_lines:
            report["comparison"] = comparison_lines
        if remote_summary is not None:
            report["remote"] = remote_summary
        if shell_summary is not None:
            report["shell"] = shell_summary

        if args.json:
            print(json.dumps(report, indent=2))
        else:
            env = report["environment"]
            mode_tag = (
                f"local_stack={args.local_mode}/{args.worker}"
                if args.local_stack
                else f"api_url={env['api_url']}"
                if api_url
                else f"self_test={args.self_test}"
            )
            print(
                f"=== rvisor e2e ({_BINARY_VERSION}, {env['system']} {env['release']} {env['machine']}, "
                f"Python {env['python']}, {mode_tag}) ==="
            )
            for r in all_results:
                tag = r.status.upper()
                print(f"[{tag:<4}] {r.tier}.{r.name:<50} ({r.duration_ms:6.2f} ms)  {r.detail}")
            if scoreboard is not None and scoreboard["runtime_comparison"]["enabled"]:
                print("\n--- Runtime Comparison (native | runsc | rvisor) ---")
                print(_format_runtime_table(scoreboard["runtime_comparison"]))
            if comparison_lines:
                print("\n--- Scoreboard Comparison vs Baseline ---")
                for line in comparison_lines:
                    print(line)
            if remote_summary is not None:
                print(f"remote_summary={json.dumps(remote_summary, sort_keys=True)}")
            if shell_summary is not None:
                print(f"shell_summary={json.dumps(shell_summary, sort_keys=True)}")
            print(f"\nSummary: {passed} passed, {skipped} skipped, {failed} failed ({len(all_results)} total)")

        return 0 if failed == 0 else 1
    finally:
        rvisor.reset_default_client()
        if local_stack is not None:
            local_stack.close()
        if mock_srv is not None:
            mock_srv.close()
        if data_srv is not None:
            data_srv.close()
        if managed_env:
            if old_url is None:
                os.environ.pop("RVISOR_API_URL", None)
            else:
                os.environ["RVISOR_API_URL"] = old_url
            if old_key is None:
                os.environ.pop("RVISOR_API_KEY", None)
            else:
                os.environ["RVISOR_API_KEY"] = old_key
            if old_key_file is None:
                os.environ.pop("RVISOR_API_KEY_FILE", None)
            else:
                os.environ["RVISOR_API_KEY_FILE"] = old_key_file
            if old_data_url is None:
                os.environ.pop("RVISOR_DATA_URL", None)
            else:
                os.environ["RVISOR_DATA_URL"] = old_data_url
            if old_rpc_url is None:
                os.environ.pop("RVISOR_RPC_URL", None)
            else:
                os.environ["RVISOR_RPC_URL"] = old_rpc_url


if __name__ == "__main__":
    raise SystemExit(main())
