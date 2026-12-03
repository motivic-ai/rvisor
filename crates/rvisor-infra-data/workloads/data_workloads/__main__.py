"""CLI entry point: `python3 -m data_workloads run ...` and `check ...`."""

from __future__ import annotations

import argparse
import json
import math
import os
from pathlib import Path
import secrets
import sys
import tempfile
import threading
from typing import Any, Sequence

from .checker import check_history_files
from .history import BadHistoryError, HistoryRecorder
from .memory import MemoryAdapter
from .ports import Adapter
from .rvisor_adapter import RvisorAdapter
from .workloads import (
    ALL_WORKLOADS,
    COMPARABLE_WORKLOADS,
    WORKLOAD_FUTURE_WAKEUP,
    WORKLOAD_LOCK_FENCING,
    WORKLOAD_QUEUE_MPMC,
    WORKLOAD_QUEUE_REVISIONS,
    WORKLOAD_RING_FANOUT,
    WorkloadConfig,
    WorkloadIncomplete,
    run_workload_threaded,
    validate_capabilities,
)


def _positive(x: float) -> bool:
    return math.isfinite(x) and x > 0.0


def _waiter_counts(raw: str) -> tuple[int, ...]:
    try:
        counts = tuple(int(n) for n in raw.split(","))
        if counts and min(counts) >= 1:
            return counts
    except ValueError:
        pass
    raise argparse.ArgumentTypeError("expected comma-separated positive waiter counts")


def _parse_workloads(raw: str) -> list[str]:
    norm = raw.strip().lower()
    if norm == "all":
        return list(ALL_WORKLOADS)
    if norm == "comparable":
        return list(COMPARABLE_WORKLOADS)
    out: list[str] = []
    for part in raw.split(","):
        name = part.strip()
        if not name:
            continue
        if name not in ALL_WORKLOADS:
            raise ValueError(
                f"unknown workload {name!r} (expected one of {ALL_WORKLOADS}, 'all', or 'comparable')"
            )
        if name not in out:
            out.append(name)
    if not out:
        raise ValueError("at least one workload must be selected")
    return out


def _format_result_row(wl: str, info: dict[str, Any], *, incomplete: bool = False) -> str:
    labels = info.get("labels") or {}
    outcomes = info.get("outcomes") or {}
    metrics = info.get("metrics") or {}
    parts = [
        "RESULT",
        f"workload={wl}",
        *(f"{k}={v}" for k, v in sorted(labels.items())),
        f"ok={outcomes.get('ok', 0)}",
        f"rejected={outcomes.get('rejected', 0)}",
        f"ambiguous={outcomes.get('ambiguous', 0)}",
        f"violations={info.get('violation_count', 0)}",
        f"incomplete={int(incomplete)}",
        f"ok_before_mark={info.get('ok_before_mark', 0)}",
        f"ok_after_mark={info.get('ok_after_mark', 0)}",
        f"duration_s={info.get('duration_s', 0.0)}",
    ]
    if wl == WORKLOAD_LOCK_FENCING:
        parts.append(f"stale_writes_refused={metrics.get('stale_writes_refused', 0)}")
        parts.append(f"lock_takeovers={metrics.get('lock_takeovers', 0)}")
    elif wl == WORKLOAD_FUTURE_WAKEUP:
        rows = metrics["by_waiter_count"].values()
        for field in ("successful_wakeups", "timeouts", "errors"):
            parts.append(f"{field}={sum(row[field] for row in rows)}")
    elif wl == WORKLOAD_RING_FANOUT:
        parts.append(f"ring_redelivered={metrics.get('ring_redelivered', 0)}")
        parts.append(f"lag_events={metrics.get('lag_events', 0)}")
    elif wl in (WORKLOAD_QUEUE_MPMC, WORKLOAD_QUEUE_REVISIONS):
        parts.append(f"order_inversions={metrics.get('order_inversions', 0)}")
    return " ".join(parts)


def _cmd_check(args: argparse.Namespace) -> int:
    paths: list[Path] = []
    for raw in args.files:
        p = Path(raw)
        if p.is_dir():
            found = sorted(p.glob("*.jsonl"))
            if not found:
                print(f"error: no .jsonl files in directory {p}", file=sys.stderr)
                return 2
            paths.extend(found)
        else:
            paths.append(p)
    try:
        summary = check_history_files(paths)
    except BadHistoryError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    text = json.dumps(summary, indent=2, sort_keys=True)
    print(text)
    if args.json_out:
        out_p = Path(args.json_out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(text + "\n", encoding="utf-8")
    return 0 if summary["ok"] else 1


def _cmd_run(args: argparse.Namespace) -> int:
    try:
        workloads = _parse_workloads(args.workloads)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    if args.clients < 1:
        print("error: --clients must be >= 1", file=sys.stderr)
        return 2
    if args.hot_keys < 1:
        print("error: --hot-keys must be >= 1", file=sys.stderr)
        return 2
    if args.payload_bytes < 8:
        print("error: --payload-bytes must be >= 8", file=sys.stderr)
        return 2

    ops_per_client = args.ops
    duration_s = args.duration
    post_mark_duration_s = args.post_mark_duration
    if ops_per_client is None and duration_s is None and post_mark_duration_s is None:
        ops_per_client = 50
    if ops_per_client is not None and ops_per_client < 1:
        print("error: --ops must be >= 1", file=sys.stderr)
        return 2
    if duration_s is not None and not _positive(duration_s):
        print("error: --duration must be > 0", file=sys.stderr)
        return 2
    if post_mark_duration_s is not None:
        if not _positive(post_mark_duration_s):
            print("error: --post-mark-duration must be > 0", file=sys.stderr)
            return 2
        if not args.mark_file:
            print("error: --post-mark-duration requires --mark-file", file=sys.stderr)
            return 2
    if not (math.isfinite(args.queue_visibility_timeout) and args.queue_visibility_timeout >= 0.0):
        print("error: --queue-visibility-timeout must be >= 0", file=sys.stderr)
        return 2
    if not _positive(args.drain_timeout):
        print("error: --drain-timeout must be > 0", file=sys.stderr)
        return 2
    for flag in ("timeout", "lock_ttl", "future_wait_timeout"):
        if not _positive(getattr(args, flag)):
            print(f"error: --{flag.replace('_', '-')} must be > 0", file=sys.stderr)
            return 2
    for flag in ("open_timeout", "lock_acquire_timeout"):
        value = getattr(args, flag)
        if not (math.isfinite(value) and value >= 0.0):
            print(f"error: --{flag.replace('_', '-')} must be >= 0", file=sys.stderr)
            return 2
    if not 0.0 <= args.stall_prob <= 1.0:
        print("error: --stall-prob must be between 0 and 1", file=sys.stderr)
        return 2

    temp_dir: tempfile.TemporaryDirectory[str] | None = None
    if args.out_dir:
        out_dir = Path(args.out_dir)
        out_dir.mkdir(parents=True, exist_ok=True)
    else:
        temp_dir = tempfile.TemporaryDirectory(prefix="data-workloads-")
        out_dir = Path(temp_dir.name)

    config = WorkloadConfig(
        name_prefix=f"wl-{secrets.token_hex(4)}",
        num_clients=args.clients,
        ops_per_client=ops_per_client,
        duration_s=duration_s,
        post_mark_duration_s=post_mark_duration_s,
        payload_bytes=args.payload_bytes,
        hot_keys=args.hot_keys,
        queue_visibility_timeout_s=args.queue_visibility_timeout,
        drain_timeout_s=args.drain_timeout,
        seed=args.seed,
        lock_ttl_s=args.lock_ttl,
        lock_acquire_timeout_s=args.lock_acquire_timeout,
        stall_prob=args.stall_prob,
        ring_cursor_mode=args.ring_cursor_mode,
        waiter_counts=args.waiter_counts,
        future_wait_timeout_s=args.future_wait_timeout,
    )

    adapter: Adapter | None = None
    try:
        if args.adapter == "memory":
            adapter = MemoryAdapter(ring_capacity=args.ring_capacity)
        elif args.adapter == "rvisor":
            urls: list[str] = []
            for raw_u in args.urls or []:
                urls.extend(part.strip() for part in raw_u.split(",") if part.strip())
            if not urls:
                env_url = os.environ.get("RVISOR_DATA_URL", "").strip()
                if env_url:
                    urls = [env_url]
            if not urls:
                print(
                    "error: --adapter rvisor requires --urls or RVISOR_DATA_URL",
                    file=sys.stderr,
                )
                return 2
            adapter = RvisorAdapter(
                urls,
                namespace=args.namespace,
                durable=args.durable,
                stale_ok=args.stale_ok,
                timeout=args.timeout,
                open_timeout=args.open_timeout,
                queue_visibility_timeout=args.queue_visibility_timeout,
                queue_ack=args.queue_ack,
                ring_capacity=args.ring_capacity,
            )
        else:
            print(f"error: unknown adapter {args.adapter!r}", file=sys.stderr)
            return 2

        for wl in workloads:
            validate_capabilities(adapter, wl)

        history_files = [out_dir / f"{wl}.jsonl" for wl in workloads]
        incomplete: dict[str, str] = {}
        lock = threading.Lock()

        def _run_one(w: str, hpath: Path) -> None:
            assert adapter is not None
            labels = adapter.labels()
            if w == WORKLOAD_FUTURE_WAKEUP and args.adapter == "rvisor" and labels["durability"] == "memory":
                labels["durability"] = "durable"  # The service always commits a Future resolve durably.
            with HistoryRecorder(
                hpath,
                workload=w,
                adapter=adapter.name,
                labels=labels,
                mark_file=args.mark_file,
                extra={"command": args.invocation, "placement": "resolver and waiters in one process"}
                if w == WORKLOAD_FUTURE_WAKEUP else None,
            ) as rec:
                try:
                    run_workload_threaded(w, adapter, config, rec)
                except WorkloadIncomplete as exc:
                    with lock:
                        incomplete[w] = str(exc)

        if args.parallel_workloads and len(workloads) > 1:
            errs: list[BaseException] = []

            def _guarded(w: str, hpath: Path) -> None:
                try:
                    _run_one(w, hpath)
                except BaseException as exc:
                    with lock:
                        errs.append(exc)

            threads = [
                threading.Thread(target=_guarded, args=(wl, hpath), name=f"wl-{wl}")
                for wl, hpath in zip(workloads, history_files)
            ]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            if errs:
                raise errs[0]
        else:
            for wl, hpath in zip(workloads, history_files):
                _run_one(wl, hpath)

        summary = check_history_files(history_files)
        violated = any(
            info["violation_count"] for wl, info in summary["workloads"].items() if wl not in incomplete
        )
        summary["incomplete"] = incomplete
        summary["ok"] = bool(summary["ok"]) and not incomplete
        summary_text = json.dumps(summary, indent=2, sort_keys=True)
        (out_dir / "summary.json").write_text(summary_text + "\n", encoding="utf-8")

        for wl in workloads:
            info = summary["workloads"].get(wl)
            if info is not None:
                print(_format_result_row(wl, info, incomplete=wl in incomplete))
        for wl, why in sorted(incomplete.items()):
            print(f"incomplete: {wl}: {why}", file=sys.stderr)
        if not summary["ok"]:
            print(summary_text, file=sys.stderr)

        if violated:
            return 1
        return 3 if incomplete else 0
    except BadHistoryError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    finally:
        if adapter is not None:
            adapter.close()
        if temp_dir is not None:
            temp_dir.cleanup()


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="python3 -m data_workloads",
        description="Run and check data-primitive workloads.",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_run = sub.add_parser("run", help="Run workloads and check recorded histories.")
    p_run.add_argument("--adapter", choices=("memory", "rvisor"), default="memory")
    p_run.add_argument("--urls", action="append", default=[])
    p_run.add_argument("--workloads", default="all")
    p_run.add_argument("--clients", type=int, default=2)
    p_run.add_argument("--ops", type=int, default=None)
    p_run.add_argument("--duration", type=float, default=None)
    p_run.add_argument("--post-mark-duration", type=float, default=None)
    p_run.add_argument("--payload-bytes", type=int, default=64)
    p_run.add_argument("--hot-keys", type=int, default=1)
    p_run.add_argument("--out-dir", default=None)
    p_run.add_argument("--mark-file", default=None)
    p_run.add_argument("--parallel-workloads", action="store_true")
    p_run.add_argument("--durable", action=argparse.BooleanOptionalAction, default=True)
    p_run.add_argument("--stale-ok", action="store_true")
    p_run.add_argument("--namespace", default="workloads")
    p_run.add_argument("--timeout", type=float, default=10.0)
    p_run.add_argument("--open-timeout", type=float, default=30.0)
    p_run.add_argument("--queue-visibility-timeout", type=float, default=15.0)
    p_run.add_argument("--queue-ack", choices=("explicit", "auto"), default="explicit")
    p_run.add_argument("--drain-timeout", type=float, default=20.0)
    p_run.add_argument("--lock-ttl", type=float, default=0.2)
    p_run.add_argument("--lock-acquire-timeout", type=float, default=1.5)
    p_run.add_argument("--stall-prob", type=float, default=0.35)
    p_run.add_argument("--ring-capacity", type=int, default=65536)
    p_run.add_argument("--ring-cursor-mode", choices=("client", "server", "both"), default="client")
    p_run.add_argument("--waiter-counts", type=_waiter_counts, default=(1,), metavar="N[,N...]")
    p_run.add_argument("--future-wait-timeout", type=float, default=5.0)
    p_run.add_argument("--seed", type=int, default=1)
    p_run.set_defaults(func=_cmd_run)

    p_check = sub.add_parser("check", help="Check one or more recorded JSONL history files.")
    p_check.add_argument("files", nargs="+")
    p_check.add_argument("--json-out", default=None)
    p_check.set_defaults(func=_cmd_check)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    sys.dont_write_bytecode = True
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        return int(exc.code) if isinstance(exc.code, int) else 2
    args.invocation = ["python3", "-m", "data_workloads", *(sys.argv[1:] if argv is None else argv)]
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
