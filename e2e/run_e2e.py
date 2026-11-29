#!/usr/bin/env python3
"""Unified end-to-end test suite and scoreboard for rvisor, driven via `from rvisor import rvisor`.

Runs against any live server selected by `RVISOR_API_URL` (local stack or remote
control plane), or self-tests against an ephemeral loopback simulator (`--self-test`).

Tiers:
  - `g1`:   Health, create, cold-boot spec/image digests, spot/on-demand tiers, idempotent
            retry, get, list, workers, terminate + wait (`exit_code == 0`, `exit_count == 1`),
            404 handling, context manager cleanup, and `rvisor.App()` lifecycle.
  - `m2`:   `sb.exec(...)` and `sb.exec(..., snapshot=True)` (clean SKIP on HTTP 501 unless `--strict`).
  - `m3`:   `sb.snapshot(...)`, `rvisor.Sandbox(image=snap)`, `sb.fork()`, and `rvisor.Sandbox.resume(...)`
            (clean SKIP on HTTP 501 unless `--strict`).
  - `perf`: Create + terminate latency scoreboard (`p50`/`p95`/`p99`/`req/s`) with `--save`/`--compare`
            regression tracking, plus optional 3-column (`native | runsc | rvisor`) runtime comparison
            (`--runtime-bench`) per `AGENTS.md` Benchmarks policy.
"""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable


# Allow running directly as `python3 e2e/run_e2e.py` without requiring `pip install -e python`.
_REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
_SDK_SRC = os.path.join(_REPO_ROOT, "python", "src")
if _SDK_SRC not in sys.path and os.path.isdir(_SDK_SRC):
    sys.path.insert(0, _SDK_SRC)

from rvisor import resolve_api_url, rvisor  # noqa: E402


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


def run_g1_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []

    def case_health_and_workers() -> str:
        health = rvisor.health()
        if not health.ok:
            raise AssertionError(f"expected /healthz ok, got {health!r}")
        workers = rvisor.workers()
        return f"health={health.status}, workers={len(workers)}"

    def case_create_idempotent_get_list_terminate() -> str:
        req_id = rvisor.generate_request_id()
        sb1 = rvisor.Sandbox.create(
            image=rvisor.Image.ubuntu_slim(),
            tier=rvisor.JobTier.ON_DEMAND,
            preemption_outcome=rvisor.PreemptionOutcome.MOVE,
            cpu_millis=500,
            memory_mib=256,
            request_id=req_id,
        )
        terminated = False
        try:
            sb2 = rvisor.Sandbox.create(
                image=rvisor.Image.ubuntu_slim(),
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

            term1 = sb1.terminate(grace_ms=5000)
            terminated = True
            final = sb1.wait(timeout=10.0)
            if final.exit is None:
                raise AssertionError(f"sandbox {sb1.id} exited without exit record")
            if final.exit.exit_code != 0:
                raise AssertionError(f"expected exit_code=0, got {final.exit.exit_code}")
            if final.exit.exit_count != 1:
                raise AssertionError(f"expected exit_count=1, got {final.exit.exit_count}")

            term2 = sb1.terminate()
            if term2.status != rvisor.TerminateOutcome.ALREADY_EXITED:
                raise AssertionError(f"second terminate expected already_exited, got {term2.status}")

            return f"job_id={sb1.id}, terminate={term1.status.value}, exit_code=0, exit_count=1"
        finally:
            if not terminated:
                try:
                    sb1.terminate()
                except rvisor.RvisorError:
                    pass

    def case_cold_boot_and_spot_tier() -> str:
        img = rvisor.Image.cold_boot(spec_digest="a" * 64, image_digest="b" * 64)
        with rvisor.Sandbox(
            image=img,
            tier=rvisor.JobTier.SPOT,
            preemption_outcome=rvisor.PreemptionOutcome.STOP,
            cpu_millis=250,
            memory_mib=128,
        ) as sb:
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
            rvisor.Sandbox.from_id("0:999999999")
        except rvisor.NotFoundError as exc:
            if exc.status != 404:
                raise AssertionError(f"expected 404, got {exc.status}")
            return "404 NotFoundError verified"
        raise AssertionError("expected NotFoundError for nonexistent sandbox 0:999999999")

    def case_app_lifecycle() -> str:
        app = rvisor.App("e2e-g1-app")
        with app.run():
            sb = rvisor.Sandbox()
            jid = sb.id
        final = rvisor.Sandbox.from_id(jid)
        if not final.info.is_exited:
            final.wait(timeout=10.0)
        return f"App.run() created and cleaned up {jid}"

    for name, fn in [
        ("health_and_workers", case_health_and_workers),
        ("create_idempotent_get_list_terminate", case_create_idempotent_get_list_terminate),
        ("cold_boot_and_spot_tier", case_cold_boot_and_spot_tier),
        ("missing_sandbox_404", case_missing_sandbox_404),
        ("app_lifecycle", case_app_lifecycle),
    ]:
        results.append(_run_case("g1", name, fn, strict=strict))
    return results


def run_m2_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []

    def case_exec_basic() -> str:
        with rvisor.Sandbox() as sb:
            res = sb.exec("echo", "rvisor-m2-ok", env={"E2E_ENV": "1"}, workdir="/tmp")
            if res.exit_code != 0:
                raise AssertionError(f"exec failed with exit_code={res.exit_code}: {res.stderr}")
            if "rvisor-m2-ok" not in res.stdout:
                raise AssertionError(f"unexpected stdout: {res.stdout!r}")
            return f"stdout={res.stdout.strip()!r}"

    def case_exec_with_snapshot() -> str:
        with rvisor.Sandbox() as sb:
            res = sb.exec("echo", "snap-step", snapshot=True)
            if res.exit_code != 0:
                raise AssertionError(f"exec snapshot failed: {res}")
            if not res.snapshot_id:
                raise AssertionError("exec(..., snapshot=True) returned empty snapshot_id")
            return f"snapshot_id={res.snapshot_id}"

    for name, fn in [
        ("exec_basic", case_exec_basic),
        ("exec_with_snapshot", case_exec_with_snapshot),
    ]:
        results.append(_run_case("m2", name, fn, strict=strict))
    return results


def run_m3_tier(*, strict: bool) -> list[CaseResult]:
    results: list[CaseResult] = []

    def case_snapshot_and_create_from_snapshot() -> str:
        with rvisor.Sandbox() as sb:
            snap = sb.snapshot(mode=rvisor.SnapshotMode.TEMPLATE)
            if not snap.snapshot_id or not snap.manifest_digest:
                raise AssertionError(f"invalid snapshot: {snap}")
            with rvisor.Sandbox(image=snap) as clone:
                return f"snapshot={snap.snapshot_id} -> clone={clone.id}"

    def case_fork_sandbox() -> str:
        with rvisor.Sandbox() as parent:
            child = parent.fork(tier=rvisor.JobTier.SPOT)
            try:
                if child.id == parent.id:
                    raise AssertionError("fork returned identical job_id")
                return f"parent={parent.id} -> fork={child.id}"
            finally:
                child.terminate()

    def case_resume_sandbox() -> str:
        sb = rvisor.Sandbox()
        sb.terminate()
        sb.wait(timeout=10.0)
        resumed = rvisor.Sandbox.resume(sb.id)
        try:
            if resumed.id != sb.id:
                raise AssertionError(f"resume changed job_id: {resumed.id} != {sb.id}")
            return f"resumed {resumed.id} (state={resumed.state})"
        finally:
            resumed.terminate()

    for name, fn in [
        ("snapshot_and_create_from_snapshot", case_snapshot_and_create_from_snapshot),
        ("fork_sandbox", case_fork_sandbox),
        ("resume_sandbox", case_resume_sandbox),
    ]:
        results.append(_run_case("m3", name, fn, strict=strict))
    return results


def run_perf_tier(
    *,
    iterations: int,
    run_runtime_bench: bool,
    strict: bool,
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
            "runtime_comparison": _collect_runtime_comparison(enabled=run_runtime_bench),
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


def _collect_runtime_comparison(*, enabled: bool) -> dict[str, Any]:
    """Three-column (`native` | `runsc` | `rvisor`) runtime comparison structure per AGENTS.md."""
    table: dict[str, Any] = {
        "enabled": enabled,
        "workload": "process spawn /bin/true",
        "native": {"status": "skipped" if not enabled else "pending"},
        "runsc": {"status": "skipped" if not enabled else "pending"},
        "rvisor": {"status": "pending", "reason": "rvisor-warden runtime not yet available in local stack"},
    }
    if not enabled:
        return table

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
                "--platform=systrap",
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
                    "platform": "systrap",
                    **metrics,
                }
            except Exception as exc:
                table["runsc"] = {
                    "status": "unavailable",
                    "version": version_line,
                    "platform": "systrap",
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
    return lines


def _format_runtime_table(rc: dict[str, Any]) -> str:
    def fmt_cell(entry: dict[str, Any]) -> str:
        if entry.get("status") == "measured":
            return f"p50={entry['p50_ms']:.2f}ms (min={entry['min_ms']:.2f}ms)"
        reason = entry.get("reason", entry.get("status", "n/a"))
        return f"{entry.get('status', 'n/a')} ({reason})"

    runsc_hdr = "runsc"
    if rc.get("runsc", {}).get("version"):
        runsc_hdr = f"runsc ({rc['runsc']['version']}, {rc['runsc'].get('platform', 'systrap')})"
    return (
        f"Workload: {rc.get('workload', 'n/a')}\n"
        f"  | native | {runsc_hdr} | rvisor |\n"
        f"  | {fmt_cell(rc['native'])} | {fmt_cell(rc['runsc'])} | {fmt_cell(rc['rvisor'])} |"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Unified rvisor SDK end-to-end test suite")
    parser.add_argument(
        "--tier",
        choices=("g1", "m2", "m3", "perf", "all"),
        default="all",
        help="Milestone tier to execute (default: all)",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="Fail on HTTP 501 instead of marking M2/M3 cases as skipped",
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
        help="Include 3-column (native | runsc | rvisor) runtime spawn comparison in perf tier",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Start an ephemeral loopback mock control plane for self-contained verification",
    )
    args = parser.parse_args(argv)

    mock_srv = None
    old_url = os.environ.get("RVISOR_API_URL")
    old_key = os.environ.get("RVISOR_API_KEY")
    if args.self_test:
        sys.path.insert(0, os.path.join(_REPO_ROOT, "python"))
        from tests.test_sdk import _MockControlPlane

        mock_srv = _MockControlPlane()
        os.environ["RVISOR_API_URL"] = mock_srv.url
        os.environ.pop("RVISOR_API_KEY", None)
        rvisor.reset_default_client()

    try:
        tiers = ["g1", "m2", "m3", "perf"] if args.tier == "all" else [args.tier]
        all_results: list[CaseResult] = []
        scoreboard: dict[str, Any] | None = None

        if "g1" in tiers:
            all_results.extend(run_g1_tier(strict=args.strict))
        if "m2" in tiers:
            all_results.extend(run_m2_tier(strict=args.strict))
        if "m3" in tiers:
            all_results.extend(run_m3_tier(strict=args.strict))
        if "perf" in tiers:
            perf_res, scoreboard = run_perf_tier(
                iterations=args.perf_iters,
                run_runtime_bench=args.runtime_bench,
                strict=args.strict,
            )
            all_results.extend(perf_res)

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
            "environment": {
                "python": platform.python_version(),
                "system": platform.system(),
                "release": platform.release(),
                "machine": platform.machine(),
                "cpu_count": os.cpu_count(),
                "self_test": args.self_test,
                "api_url": _safe_api_url(),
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

        if args.json:
            print(json.dumps(report, indent=2))
        else:
            env = report["environment"]
            print(
                f"=== rvisor e2e ({env['system']} {env['release']} {env['machine']}, "
                f"Python {env['python']}, self_test={args.self_test}) ==="
            )
            for r in all_results:
                tag = r.status.upper()
                print(f"[{tag:<4}] {r.tier}.{r.name:<38} ({r.duration_ms:6.2f} ms)  {r.detail}")
            if scoreboard is not None and scoreboard["runtime_comparison"]["enabled"]:
                print("\n--- Runtime Comparison (native | runsc | rvisor) ---")
                print(_format_runtime_table(scoreboard["runtime_comparison"]))
            if comparison_lines:
                print("\n--- Scoreboard Comparison vs Baseline ---")
                for line in comparison_lines:
                    print(line)
            print(f"\nSummary: {passed} passed, {skipped} skipped, {failed} failed ({len(all_results)} total)")

        return 0 if failed == 0 else 1
    finally:
        rvisor.reset_default_client()
        if mock_srv is not None:
            mock_srv.close()
            if old_url is None:
                os.environ.pop("RVISOR_API_URL", None)
            else:
                os.environ["RVISOR_API_URL"] = old_url
            if old_key is None:
                os.environ.pop("RVISOR_API_KEY", None)
            else:
                os.environ["RVISOR_API_KEY"] = old_key


if __name__ == "__main__":
    raise SystemExit(main())
