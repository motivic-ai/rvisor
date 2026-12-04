"""Perf tier: latency scoreboard, regression comparison, and 3-column runtime comparison."""

from __future__ import annotations

import json
import os
import platform
import secrets
import shutil
import statistics
import subprocess
import tempfile
import time
from typing import Any, Callable, Mapping

from harness import (
    CaseResult,
    _REPO_ROOT,
    _find_workspace_binary,
    _percentile,
    _run_case,
    _safe_api_url,
    _terminate_process_group,
    rvisor,
)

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




def _collect_runtime_comparison(
    *,
    enabled: bool,
    warden_bin: str | None = None,
    runsc_platform: str = "systrap",
    startup_iters: int = 5,
    syscall_iters: int = 50_000,
    pagefault_pages: int = 512,
    _find_bin: Callable[..., str | None] | None = None,
    _which: Callable[[str], str | None] | None = None,
) -> dict[str, Any]:
    """Three-column (`native` | `runsc` | `rvisor`) runtime comparison structure per AGENTS.md.

    Prefers the compiled `rvisor-bench runtime --json` scoreboard (which runs the
    freestanding multi-arch 6-syscall static ELF probe across start-up, syscall,
    page-fault, host PSS memory, snapshot, and restore), falling back to a minimal
    `/bin/true` spawn probe if `rvisor-bench` is not built on disk.
    """
    find_bin = _find_bin or _find_workspace_binary
    which_fn = _which or shutil.which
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

    bench_bin = find_bin("rvisor-bench", prefer_release=True)
    if bench_bin:
        resolved_warden = warden_bin or find_bin("rvisor-warden", prefer_release=True)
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

    true_bin = which_fn("true") or "/bin/true"
    table["native"] = {
        "status": "measured",
        "command": [true_bin],
        **_measure_command_ms([true_bin], runs=10),
    }

    runsc_bin = which_fn("runsc")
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

