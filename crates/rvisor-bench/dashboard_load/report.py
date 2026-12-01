#!/usr/bin/env python3
"""Summarize one or more JSONL outputs from load.py into fixed-width tables."""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import json
import math
from pathlib import Path
from typing import Any, Sequence


_ROUTE_ORDER = ("sandboxes_list", "workers_list", "sandbox_detail")


def nearest_rank(sorted_values: Sequence[float], pct: int | float) -> float | None:
    """Nearest-rank percentile on an already-sorted sequence (pct in (0, 100])."""
    n = len(sorted_values)
    if n == 0:
        return None
    rank = (pct * n + 99) // 100 if isinstance(pct, int) else math.ceil((pct / 100.0) * n)
    return sorted_values[min(max(rank, 1), n) - 1]


@dataclass(frozen=True)
class RouteSummary:
    route: str
    n: int
    errors: int
    actual_p50_ms: float | None
    actual_p95_ms: float | None
    actual_p99_ms: float | None
    actual_max_ms: float | None
    intended_p50_ms: float | None
    intended_p95_ms: float | None
    intended_p99_ms: float | None
    intended_max_ms: float | None
    req_per_viewer_min: float
    mean_bytes: float
    max_bytes: int
    bytes_per_viewer_min: float


@dataclass(frozen=True)
class FileSummary:
    path: str
    meta: dict[str, Any]
    complete: dict[str, Any]
    routes: list[RouteSummary]
    skipped_routes: list[tuple[str, str]]
    violations_by_kind: dict[str, int]
    exited_entries_first_list: int | None
    churn_intended_rate: float
    churn_achieved_rate: float
    churn_intended_events: int
    churn_succeeded_events: int
    churn_failed_events: int
    list_lateness_ms: tuple[float | None, float | None, float | None] = (None, None, None)
    list_reads_checked: int = 0
    harness_cpu_s: float | None = None
    window_s: float | None = None
    seed_retries: int = 0
    seed_failures: int = 0
    dropped_polls: int | None = None
    half_p50_ms: dict[str, tuple[float | None, float | None]] = field(default_factory=dict)


def summarize_file(path: str | Path) -> FileSummary:
    meta: dict[str, Any] = {}
    complete: dict[str, Any] = {}
    by_route: dict[str, list[dict[str, Any]]] = {}
    skipped: list[tuple[str, str]] = []
    violations: dict[str, int] = {"missing": 0, "duplicate": 0}
    viewers_seen: set[int] = set()
    first_exited: int | None = None
    churn_ok = 0
    churn_fail = 0
    min_send: float | None = None
    max_done: float | None = None

    with open(path, "r", encoding="utf-8") as fh:
        for raw_line in fh:
            line = raw_line.strip()
            if not line:
                continue
            rec = json.loads(line)
            rtype = rec.get("type")
            if rtype == "meta":
                meta = rec
            elif rtype == "complete":
                complete = rec
            elif rtype == "request":
                route = str(rec.get("route", "unknown"))
                by_route.setdefault(route, []).append(rec)
                if isinstance(rec.get("viewer"), int):
                    viewers_seen.add(rec["viewer"])
                s = rec.get("actual_send_s")
                d = rec.get("done_s")
                if isinstance(s, (int, float)):
                    min_send = float(s) if min_send is None else min(min_send, float(s))
                if isinstance(d, (int, float)):
                    max_done = float(d) if max_done is None else max(max_done, float(d))
                if (
                    first_exited is None
                    and route == "sandboxes_list"
                    and isinstance(rec.get("exited_count"), int)
                ):
                    first_exited = rec["exited_count"]
            elif rtype == "route_skip":
                skipped.append(
                    (str(rec.get("route", "unknown")), str(rec.get("reason", "skipped")))
                )
            elif rtype == "violation":
                kind = str(rec.get("kind", "unknown"))
                violations[kind] = violations.get(kind, 0) + 1
            elif rtype == "churn":
                if rec.get("ok"):
                    churn_ok += 1
                else:
                    churn_fail += 1

    args = meta.get("args") if isinstance(meta.get("args"), dict) else {}
    viewers = int(args.get("viewers", len(viewers_seen) or 1))

    # Derive duration from the completion record, falling back to request records (never --duration).
    comp_dur = complete.get("window_s")
    if comp_dur is None:
        comp_dur = complete.get("duration_actual_s")
    if isinstance(comp_dur, (int, float)):
        duration_s = max(0.0, float(comp_dur))
    elif min_send is not None and max_done is not None:
        duration_s = max(0.0, max_done - min_send)
    else:
        duration_s = 0.0

    viewer_minutes = (viewers * duration_s / 60.0) if (viewers > 0 and duration_s > 0.0) else 0.0

    route_names = [r for r in _ROUTE_ORDER if r in by_route]
    route_names.extend(sorted(r for r in by_route if r not in _ROUTE_ORDER))

    route_summaries: list[RouteSummary] = []
    for route in route_names:
        recs = by_route[route]
        n = len(recs)
        errors = sum(
            1
            for r in recs
            if r.get("error") is not None or not (200 <= int(r.get("status", 0)) < 300)
        )
        act_ms = sorted(float(r["actual_latency_s"]) * 1000.0 for r in recs)
        int_ms = sorted(
            float(r["intended_latency_s"]) * 1000.0
            for r in recs
            if isinstance(r.get("intended_latency_s"), (int, float))
        )
        byte_vals = [int(r.get("bytes", 0)) for r in recs]
        total_bytes = sum(byte_vals)
        route_summaries.append(
            RouteSummary(
                route=route,
                n=n,
                errors=errors,
                actual_p50_ms=nearest_rank(act_ms, 50),
                actual_p95_ms=nearest_rank(act_ms, 95),
                actual_p99_ms=nearest_rank(act_ms, 99),
                actual_max_ms=act_ms[-1] if act_ms else None,
                intended_p50_ms=nearest_rank(int_ms, 50),
                intended_p95_ms=nearest_rank(int_ms, 95),
                intended_p99_ms=nearest_rank(int_ms, 99),
                intended_max_ms=int_ms[-1] if int_ms else None,
                req_per_viewer_min=(n / viewer_minutes) if viewer_minutes > 0.0 else 0.0,
                mean_bytes=(total_bytes / n) if n else 0.0,
                max_bytes=max(byte_vals) if byte_vals else 0,
                bytes_per_viewer_min=(total_bytes / viewer_minutes) if viewer_minutes > 0.0 else 0.0,
            )
        )

    # The burst starts at the middle of the window, so the two halves are different regimes.
    half_p50_ms: dict[str, tuple[float | None, float | None]] = {}
    start = complete.get("measure_start_s")
    if isinstance(start, (int, float)) and duration_s > 0.0:
        middle = float(start) + duration_s / 2.0
        for route in route_names:
            halves: tuple[list[float], list[float]] = ([], [])
            for r in by_route[route]:
                if isinstance(r.get("actual_send_s"), (int, float)):
                    halves[float(r["actual_send_s"]) >= middle].append(float(r["actual_latency_s"]) * 1000.0)
            half_p50_ms[route] = (nearest_rank(sorted(halves[0]), 50), nearest_rank(sorted(halves[1]), 50))

    list_recs = by_route.get("sandboxes_list", [])
    late_ms = sorted(
        float(r["lateness_s"]) * 1000.0
        for r in list_recs
        if isinstance(r.get("lateness_s"), (int, float))
    )

    exited_obs: int | None = (
        int(complete["first_list_exited_entries"])
        if complete.get("first_list_exited_entries") is not None
        else first_exited
    )
    raw_cpu = complete.get("harness_cpu_s")
    harness_cpu_s = float(raw_cpu) if isinstance(raw_cpu, (int, float)) else None
    window_s = float(comp_dur) if isinstance(comp_dur, (int, float)) else None
    raw_dropped = complete.get("dropped_polls")
    dropped_polls = (
        int(raw_dropped)
        if isinstance(raw_dropped, int) and not isinstance(raw_dropped, bool)
        else None
    )

    return FileSummary(
        path=str(path),
        meta=meta,
        complete=complete,
        routes=route_summaries,
        skipped_routes=skipped,
        violations_by_kind=violations,
        exited_entries_first_list=exited_obs,
        churn_intended_rate=float(
            complete.get("churn_intended_rate_per_s", args.get("event_rate", 0.0))
        ),
        churn_achieved_rate=float(
            complete.get(
                "churn_achieved_rate_per_s",
                (churn_ok / duration_s) if duration_s > 0.0 else 0.0,
            )
        ),
        churn_intended_events=int(complete.get("churn_intended_events", 0)),
        churn_succeeded_events=int(complete.get("churn_succeeded_events", churn_ok)),
        churn_failed_events=int(complete.get("churn_failed_events", churn_fail)),
        list_lateness_ms=(
            nearest_rank(late_ms, 50),
            nearest_rank(late_ms, 99),
            late_ms[-1] if late_ms else None,
        ),
        list_reads_checked=sum(1 for r in list_recs if r.get("checked") is True),
        harness_cpu_s=harness_cpu_s,
        window_s=window_s,
        seed_retries=int(complete.get("seed_retries", 0)),
        seed_failures=int(complete.get("seed_failures", 0)),
        dropped_polls=dropped_polls,
        half_p50_ms=half_p50_ms,
    )


def _fmt_ms(val: float | None) -> str:
    return "-" if val is None else f"{val:.2f}"


def format_report(summary: FileSummary) -> str:
    args = summary.meta.get("args") if isinstance(summary.meta.get("args"), dict) else {}
    lines = [f"=== {summary.path} ==="]
    if args:
        lines.append(
            "params: "
            f"resources={args.get('resources')} history={args.get('history')} "
            f"viewers={args.get('viewers')} duration={args.get('duration')}s "
            f"interval={args.get('interval')}s detail={args.get('detail_per_poll')} "
            f"event_rate={args.get('event_rate')}/s "
            f"burst={args.get('burst_factor')}x/{args.get('burst_seconds')}s "
            f"seed={args.get('seed')}"
        )

    headers = (
        "route", "n", "err",
        "act_p50", "act_p95", "act_p99", "act_max",
        "int_p50", "int_p95", "int_p99", "int_max",
        "req/vm", "mean_B", "max_B", "B/vm",
    )
    rows = [
        (
            r.route,
            str(r.n),
            str(r.errors),
            _fmt_ms(r.actual_p50_ms),
            _fmt_ms(r.actual_p95_ms),
            _fmt_ms(r.actual_p99_ms),
            _fmt_ms(r.actual_max_ms),
            _fmt_ms(r.intended_p50_ms),
            _fmt_ms(r.intended_p95_ms),
            _fmt_ms(r.intended_p99_ms),
            _fmt_ms(r.intended_max_ms),
            f"{r.req_per_viewer_min:.1f}",
            f"{r.mean_bytes:.1f}",
            str(r.max_bytes),
            f"{r.bytes_per_viewer_min:.1f}",
        )
        for r in summary.routes
    ]

    widths = [
        max(len(headers[i]), *(len(row[i]) for row in rows)) if rows else len(headers[i])
        for i in range(len(headers))
    ]

    def _fmt_row(cells: Sequence[str]) -> str:
        return "  ".join(
            cells[0].ljust(widths[0]) if i == 0 else cells[i].rjust(widths[i])
            for i in range(len(cells))
        )

    lines.append("latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute")
    lines.append(_fmt_row(headers))
    lines.append("  ".join("-" * w for w in widths))
    if rows:
        lines.extend(_fmt_row(row) for row in rows)
    else:
        lines.append("(no request records)")

    p50, p99, mx = summary.list_lateness_ms
    lines.append(
        "list send lateness ms "
        f"p50={_fmt_ms(p50)} p99={_fmt_ms(p99)} max={_fmt_ms(mx)}; "
        f"list reads checked={summary.list_reads_checked}"
    )
    if summary.half_p50_ms:
        lines.append(
            "act_p50 ms by half of the window (first / second): "
            + ", ".join(
                f"{route}={_fmt_ms(first)} / {_fmt_ms(second)}"
                for route, (first, second) in summary.half_p50_ms.items()
            )
        )
    dropped_str = "-" if summary.dropped_polls is None else str(summary.dropped_polls)
    lines.append(f"dropped_polls: {dropped_str}")

    if summary.harness_cpu_s is not None and summary.window_s is not None:
        pct = (100.0 * summary.harness_cpu_s / summary.window_s) if summary.window_s > 0.0 else 0.0
        lines.append(
            f"harness: cpu {summary.harness_cpu_s:.2f} core-s over "
            f"{summary.window_s:.2f} s ({pct:.1f}% of one core)"
        )
    else:
        lines.append("harness: cpu - core-s over - s (-% of one core)")

    lines.append(f"seeding: retries={summary.seed_retries} failures={summary.seed_failures}")

    if summary.skipped_routes:
        skip_str = ", ".join(f"{r} ({reason})" for r, reason in summary.skipped_routes)
        lines.append(f"skipped_routes: {skip_str}")

    lines.append(
        "churn: "
        f"intended={summary.churn_intended_rate:.2f}/s ({summary.churn_intended_events} events), "
        f"achieved={summary.churn_achieved_rate:.2f}/s "
        f"({summary.churn_succeeded_events} ok, {summary.churn_failed_events} failed)"
    )
    exited_str = (
        "none" if summary.exited_entries_first_list is None else str(summary.exited_entries_first_list)
    )
    lines.append(f"exited_entries_first_list: {exited_str}")

    viol_parts = [f"{k}={v}" for k, v in sorted(summary.violations_by_kind.items())]
    lines.append(f"violations: {', '.join(viol_parts)}")

    comp = summary.complete
    if comp:
        status_s = "ok" if comp.get("cleanup_all_terminated") else "incomplete"
        in_doubt = comp.get("cleanup_in_doubt")
        in_doubt_part = f", in_doubt={in_doubt}" if in_doubt is not None else ""
        lines.append(
            f"cleanup: {status_s} "
            f"(terminated={comp.get('cleanup_terminated_total')}/{comp.get('cleanup_created_total')}, "
            f"remaining={comp.get('cleanup_remaining')}{in_doubt_part}, "
            f"errors={comp.get('cleanup_errors')})"
        )
    else:
        lines.append("cleanup: missing completion record")

    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Render fixed-width per-file summary tables from load.py JSONL files."
    )
    parser.add_argument("files", nargs="+", help="One or more JSONL files produced by load.py.")
    args = parser.parse_args(argv)
    print("\n\n".join(format_report(summarize_file(path)) for path in args.files))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
