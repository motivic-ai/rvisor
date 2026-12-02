#!/usr/bin/env python3
"""Summarize one or more JSONL outputs from load.py into fixed-width tables."""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import json
import math
from pathlib import Path
from typing import Any, Sequence


_ROUTE_ORDER = ("sandboxes_list", "workers_list", "sandbox_detail", "sandbox_metrics")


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
class ErrorRow:
    side: str
    route: str
    status_or_transport: str
    code: str
    count: int
    samples: list[dict[str, Any]] = field(default_factory=list)


@dataclass(frozen=True)
class SeriesSummary:
    seconds: int
    first_half_events_per_s: float | None
    second_half_events_per_s: float | None
    max_backlog: int
    max_backlog_second: int
    backlog_seconds: int
    first_backlog_second: int | None
    read_p50_with_backlog_ms: float | None
    read_max_with_backlog_ms: float | None
    read_p50_without_backlog_ms: float | None
    read_max_without_backlog_ms: float | None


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
    page_routes: list[RouteSummary] = field(default_factory=list)
    error_rows: list[ErrorRow] = field(default_factory=list)
    series_summary: SeriesSummary | None = None
    paged_anomalies: dict[str, Any] | None = None
    in_doubt_records: list[dict[str, Any]] = field(default_factory=list)


def _summarize_records(
    route_label: str, recs: Sequence[dict[str, Any]], viewer_minutes: float
) -> RouteSummary:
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
    return RouteSummary(
        route=route_label,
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


def _extract_error_rows(complete: dict[str, Any]) -> list[ErrorRow]:
    breakdown = complete.get("error_breakdown")
    if not isinstance(breakdown, dict):
        return []
    rows: list[ErrorRow] = []
    side_order = ["viewer", "churn"] + sorted(
        s for s in breakdown if s not in ("viewer", "churn")
    )
    for side in side_order:
        routes_map = breakdown.get(side)
        if not isinstance(routes_map, dict):
            continue
        for route in sorted(routes_map):
            bucket = routes_map[route]
            if not isinstance(bucket, dict):
                continue
            samples_map = bucket.get("samples") if isinstance(bucket.get("samples"), dict) else {}
            by_sc = bucket.get("by_status_code") if isinstance(bucket.get("by_status_code"), dict) else {}
            for sc_key in sorted(by_sc):
                cnt = int(by_sc[sc_key])
                if cnt <= 0:
                    continue
                status_part, _sep, code_part = str(sc_key).partition(":")
                rows.append(
                    ErrorRow(
                        side=side,
                        route=str(route),
                        status_or_transport=f"http_{status_part}",
                        code=code_part or "(none)",
                        count=cnt,
                        samples=list(samples_map.get(sc_key, [])),
                    )
                )
            by_tr = bucket.get("by_transport") if isinstance(bucket.get("by_transport"), dict) else {}
            for tkind in sorted(by_tr):
                cnt = int(by_tr[tkind])
                if cnt <= 0:
                    continue
                rows.append(
                    ErrorRow(
                        side=side,
                        route=str(route),
                        status_or_transport="transport",
                        code=str(tkind),
                        count=cnt,
                        samples=list(samples_map.get(f"transport:{tkind}", [])),
                    )
                )
    return rows


def _summarize_series(
    series: Sequence[dict[str, Any]],
    all_requests: Sequence[dict[str, Any]],
    measure_start_s: float | None,
    duration_s: float,
) -> SeriesSummary | None:
    if not series:
        return None
    ordered = sorted(series, key=lambda r: int(r.get("second", 0)))
    n_secs = len(ordered)

    if duration_s > 0.0:
        half = duration_s / 2.0
        first_events = 0.0
        second_events = 0.0
        first_span = 0.0
        second_span = 0.0
        for r in ordered:
            lo = float(int(r.get("second", 0)))
            hi = min(duration_s, lo + 1.0)
            span = hi - lo
            if lo < 0.0 or span <= 0.0:
                continue
            ev = float(
                int(r.get("creates_completed", 0)) + int(r.get("terminates_completed", 0))
            )
            f_ov = max(0.0, min(hi, half) - lo)
            s_ov = max(0.0, hi - max(lo, half))
            if f_ov > 0.0:
                first_events += ev * (f_ov / span)
                first_span += f_ov
            if s_ov > 0.0:
                second_events += ev * (s_ov / span)
                second_span += s_ov
        first_rate = (first_events / first_span) if first_span > 0.0 else None
        second_rate = (second_events / second_span) if second_span > 0.0 else None
    else:
        mid = max(1, n_secs // 2)
        first_recs = ordered[:mid]
        second_recs = ordered[mid:]
        first_span = float(len(first_recs))
        second_span = float(len(second_recs))
        first_events = float(
            sum(
                int(r.get("creates_completed", 0)) + int(r.get("terminates_completed", 0))
                for r in first_recs
            )
        )
        second_events = float(
            sum(
                int(r.get("creates_completed", 0)) + int(r.get("terminates_completed", 0))
                for r in second_recs
            )
        )
        first_rate = (first_events / first_span) if first_span > 0.0 else None
        second_rate = (second_events / second_span) if second_span > 0.0 else None

    max_backlog = -1
    max_backlog_sec = 0
    backlog_sec_set: set[int] = set()
    first_backlog_sec: int | None = None
    for r in ordered:
        sec = int(r.get("second", 0))
        bl = int(r.get("churn_backlog", 0))
        if bl > max_backlog:
            max_backlog = bl
            max_backlog_sec = sec
        if bl > 0:
            backlog_sec_set.add(sec)
            if first_backlog_sec is None:
                first_backlog_sec = sec
    if max_backlog < 0:
        max_backlog = 0

    with_bl_ms: list[float] = []
    without_bl_ms: list[float] = []
    if measure_start_s is not None and all_requests:
        for req in all_requests:
            d = req.get("done_s")
            lat = req.get("actual_latency_s")
            if isinstance(d, (int, float)) and isinstance(lat, (int, float)):
                sec = max(0, int(float(d) - measure_start_s))
                val_ms = float(lat) * 1000.0
                if sec in backlog_sec_set:
                    with_bl_ms.append(val_ms)
                else:
                    without_bl_ms.append(val_ms)
        with_bl_ms.sort()
        without_bl_ms.sort()
        p50_w = nearest_rank(with_bl_ms, 50)
        max_w = with_bl_ms[-1] if with_bl_ms else None
        p50_wo = nearest_rank(without_bl_ms, 50)
        max_wo = without_bl_ms[-1] if without_bl_ms else None
    else:
        w_p50s: list[float] = []
        w_maxs: list[float] = []
        wo_p50s: list[float] = []
        wo_maxs: list[float] = []
        for r in ordered:
            sec = int(r.get("second", 0))
            p50 = r.get("viewer_p50_ms")
            mx = r.get("viewer_max_ms")
            if sec in backlog_sec_set:
                if isinstance(p50, (int, float)):
                    w_p50s.append(float(p50))
                if isinstance(mx, (int, float)):
                    w_maxs.append(float(mx))
            else:
                if isinstance(p50, (int, float)):
                    wo_p50s.append(float(p50))
                if isinstance(mx, (int, float)):
                    wo_maxs.append(float(mx))
        w_p50s.sort()
        wo_p50s.sort()
        p50_w = nearest_rank(w_p50s, 50)
        max_w = max(w_maxs) if w_maxs else None
        p50_wo = nearest_rank(wo_p50s, 50)
        max_wo = max(wo_maxs) if wo_maxs else None

    return SeriesSummary(
        seconds=n_secs,
        first_half_events_per_s=first_rate,
        second_half_events_per_s=second_rate,
        max_backlog=max_backlog,
        max_backlog_second=max_backlog_sec,
        backlog_seconds=len(backlog_sec_set),
        first_backlog_second=first_backlog_sec,
        read_p50_with_backlog_ms=p50_w,
        read_max_with_backlog_ms=max_w,
        read_p50_without_backlog_ms=p50_wo,
        read_max_without_backlog_ms=max_wo,
    )


def summarize_file(path: str | Path) -> FileSummary:
    meta: dict[str, Any] = {}
    complete: dict[str, Any] = {}
    by_route: dict[str, list[dict[str, Any]]] = {}
    by_page: dict[int, list[dict[str, Any]]] = {}
    all_requests: list[dict[str, Any]] = []
    series_recs: list[dict[str, Any]] = []
    in_doubt_recs: list[dict[str, Any]] = []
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
                all_requests.append(rec)
                route = str(rec.get("route", "unknown"))
                by_route.setdefault(route, []).append(rec)
                if route == "sandboxes_list" and isinstance(rec.get("page"), int):
                    by_page.setdefault(rec["page"], []).append(rec)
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
            elif rtype == "second":
                series_recs.append(rec)
            elif rtype == "in_doubt_resolved":
                in_doubt_recs.append(rec)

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

    route_summaries = [
        _summarize_records(route, by_route[route], viewer_minutes) for route in route_names
    ]
    page_routes = [
        _summarize_records(f"sandboxes_list[p={p}]", by_page[p], viewer_minutes)
        for p in sorted(by_page)
    ]

    # The burst starts at the middle of the window, so the two halves are different regimes.
    half_p50_ms: dict[str, tuple[float | None, float | None]] = {}
    start = complete.get("measure_start_s")
    start_f = float(start) if isinstance(start, (int, float)) else None
    if start_f is not None and duration_s > 0.0:
        middle = start_f + duration_s / 2.0
        for route in route_names:
            halves: tuple[list[float], list[float]] = ([], [])
            for r in by_route[route]:
                if isinstance(r.get("actual_send_s"), (int, float)):
                    halves[float(r["actual_send_s"]) >= middle].append(
                        float(r["actual_latency_s"]) * 1000.0
                    )
            half_p50_ms[route] = (
                nearest_rank(sorted(halves[0]), 50),
                nearest_rank(sorted(halves[1]), 50),
            )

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
    raw_pa = complete.get("paged_anomalies")
    paged_anomalies = raw_pa if isinstance(raw_pa, dict) else None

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
        page_routes=page_routes,
        error_rows=_extract_error_rows(complete),
        series_summary=_summarize_series(series_recs, all_requests, start_f, duration_s),
        paged_anomalies=paged_anomalies,
        in_doubt_records=in_doubt_recs,
    )


def _fmt_ms(val: float | None) -> str:
    return "-" if val is None else f"{val:.2f}"


def _fmt_rate(val: float | None) -> str:
    return "-" if val is None else f"{val:.2f}"


def _format_table(headers: Sequence[str], rows: Sequence[Sequence[str]], left_cols: int = 1) -> list[str]:
    widths = [
        max(len(headers[i]), *(len(row[i]) for row in rows)) if rows else len(headers[i])
        for i in range(len(headers))
    ]

    def _fmt_row(cells: Sequence[str]) -> str:
        return "  ".join(
            cells[i].ljust(widths[i]) if i < left_cols else cells[i].rjust(widths[i])
            for i in range(len(cells))
        )

    out = [_fmt_row(headers), "  ".join("-" * w for w in widths)]
    out.extend(_fmt_row(row) for row in rows)
    return out


def format_report(summary: FileSummary) -> str:
    args = summary.meta.get("args") if isinstance(summary.meta.get("args"), dict) else {}
    lines = [f"=== {summary.path} ==="]
    if args:
        if args.get("burst_rate") is not None:
            burst_str = f"{args.get('burst_rate')}/s/{args.get('burst_seconds')}s"
        else:
            burst_str = f"{args.get('burst_factor')}x/{args.get('burst_seconds')}s"
        extra_parts: list[str] = []
        if args.get("list_mode") == "paged":
            extra_parts.append(
                f"list_mode=paged(limit={args.get('page_limit')},pages={args.get('pages_per_poll')})"
            )
        if args.get("metrics_per_poll"):
            extra_parts.append(f"metrics={args.get('metrics_per_poll')}")
        if args.get("calibrate"):
            extra_parts.append(
                f"calibrate={args.get('calibrate_start')}+{args.get('calibrate_step')}/s"
                f"x{args.get('calibrate_seconds')}s"
            )
        extra = (" " + " ".join(extra_parts)) if extra_parts else ""
        lines.append(
            "params: "
            f"resources={args.get('resources')} history={args.get('history')} "
            f"viewers={args.get('viewers')} duration={args.get('duration')}s "
            f"interval={args.get('interval')}s detail={args.get('detail_per_poll')} "
            f"event_rate={args.get('event_rate')}/s "
            f"burst={burst_str} "
            f"seed={args.get('seed')}{extra}"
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

    lines.append("latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute")
    if rows:
        lines.extend(_format_table(headers, rows, left_cols=1))
    else:
        lines.extend(_format_table(headers, [], left_cols=1))
        lines.append("(no request records)")

    if summary.page_routes:
        p_headers = ("page", "n", "err", "act_p50", "act_p95", "act_p99", "act_max", "mean_B", "max_B")
        p_rows = [
            (
                r.route,
                str(r.n),
                str(r.errors),
                _fmt_ms(r.actual_p50_ms),
                _fmt_ms(r.actual_p95_ms),
                _fmt_ms(r.actual_p99_ms),
                _fmt_ms(r.actual_max_ms),
                f"{r.mean_bytes:.1f}",
                str(r.max_bytes),
            )
            for r in summary.page_routes
        ]
        lines.append("paged list by page position:")
        lines.extend(_format_table(p_headers, p_rows, left_cols=1))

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

    if summary.series_summary is not None:
        ss = summary.series_summary
        first_bl = "-" if ss.first_backlog_second is None else f"s={ss.first_backlog_second}"
        lines.append(
            "series: completed/s (first / second)="
            f"{_fmt_rate(ss.first_half_events_per_s)} / {_fmt_rate(ss.second_half_events_per_s)}; "
            f"max_backlog={ss.max_backlog} at s={ss.max_backlog_second} "
            f"(backlog_secs={ss.backlog_seconds}/{ss.seconds}, first_backlog={first_bl})"
        )
        lines.append(
            "read latency ms (backlog secs / no-backlog secs): "
            f"p50={_fmt_ms(ss.read_p50_with_backlog_ms)} / {_fmt_ms(ss.read_p50_without_backlog_ms)}, "
            f"max={_fmt_ms(ss.read_max_with_backlog_ms)} / {_fmt_ms(ss.read_max_without_backlog_ms)}"
        )

    if summary.error_rows:
        lines.append("errors by side/route:")
        e_headers = ("side", "route", "kind", "code", "count", "first_s", "sample")
        e_rows: list[tuple[str, ...]] = []
        for er in summary.error_rows:
            if er.samples:
                s0 = er.samples[0]
                first_s = str(s0.get("second", "-"))
                msg = str(s0.get("message", ""))
                exc_name = str(s0.get("exception", ""))
                if exc_name and msg:
                    sample_s = f"{exc_name}: {msg}"
                elif msg:
                    sample_s = msg
                elif exc_name:
                    sample_s = exc_name
                else:
                    sample_s = "-"
                if len(sample_s) > 80:
                    cut = 77
                    idx = sample_s.find("[redacted]", max(0, cut - 9), cut + 9)
                    if idx != -1 and idx < cut < idx + 10:
                        cut = idx
                    sample_s = sample_s[:cut] + "..."
            else:
                first_s = "-"
                sample_s = "-"
            e_rows.append(
                (er.side, er.route, er.status_or_transport, er.code, str(er.count), first_s, sample_s)
            )
        lines.extend(_format_table(e_headers, e_rows, left_cols=4))

    if summary.paged_anomalies is not None:
        counts = summary.paged_anomalies.get("counts", {})
        if isinstance(counts, dict):
            lines.append(
                "paged_anomalies: "
                + ", ".join(f"{k}={counts.get(k, 0)}" for k in ("cursor_refused", "repeated_entry", "skipped_entry"))
            )

    comp = summary.complete
    if isinstance(comp.get("calibrate"), dict):
        cal = comp["calibrate"]
        failing = cal.get("failing_step")
        intended_val = cal.get("last_held_intended_rate_per_s")
        intended_part = (
            f" (intended={float(intended_val):.2f}/s)"
            if isinstance(intended_val, (int, float))
            else ""
        )
        if isinstance(failing, dict):
            lines.append(
                f"calibrate: last_held={float(cal.get('last_held_rate_per_s', 0.0)):.2f}/s{intended_part}; "
                f"failed step={failing.get('step')} at {float(failing.get('intended_rate_per_s', 0.0)):.2f}/s "
                f"({failing.get('reason')}, achieved={float(failing.get('achieved_rate_per_s', 0.0)):.2f}/s)"
            )
        else:
            lines.append(
                f"calibrate: last_held={float(cal.get('last_held_rate_per_s', 0.0)):.2f}/s{intended_part} (interrupted)"
            )

    exited_str = (
        "none" if summary.exited_entries_first_list is None else str(summary.exited_entries_first_list)
    )
    lines.append(f"exited_entries_first_list: {exited_str}")

    viol_parts = [f"{k}={v}" for k, v in sorted(summary.violations_by_kind.items())]
    lines.append(f"violations: {', '.join(viol_parts)}")

    if comp and (
        comp.get("in_doubt_total", 0)
        or comp.get("cleanup_resolved_in_doubt", 0)
        or summary.in_doubt_records
    ):
        existed_cnt = sum(1 for r in summary.in_doubt_records if r.get("sandbox_existed") is True)
        not_existed_cnt = sum(1 for r in summary.in_doubt_records if r.get("sandbox_existed") is False)
        lines.append(
            "in_doubt: "
            f"total={comp.get('in_doubt_total', 0)}, "
            f"resolved_during_run={comp.get('in_doubt_resolved_during_run', 0)}, "
            f"resolved_at_cleanup={comp.get('cleanup_resolved_in_doubt', 0)}, "
            f"unresolved={comp.get('cleanup_in_doubt', 0)} "
            f"(existed={existed_cnt}, created_on_resolve={not_existed_cnt})"
        )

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
